//! English evidence in rendered Markdown. Use the existing Markdown parser for
//! block boundaries. Only compare explicit statements with an intact heading
//! path and an exact subject, action and scope after a small set of rewrites.
pub(super) mod support;

use super::{cmark, edition, focus, markdown};
use focus::vocabulary::location_restriction;
use pulldown_cmark::{Event, Parser, Tag};
use serde::Serialize;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKind {
    Quantity,
    Polarity,
    Condition,
}

// Sibling qualifications are unordered. Each subtree stays intact, including
// its heading, so moving a condition to another group changes the key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum Qualification {
    Except(String),
    Section(String),
}

impl Qualification {
    fn subtree(text: &str, owner: u8) -> Self {
        let text = text
            .split(focus::COLLAPSED_PREFIX)
            .next()
            .unwrap_or_default();
        let lines = text.lines().map(str::trim).filter(|s| !s.is_empty());
        let mut normalized = String::new();
        let mut plain_wrapper = false;
        for (i, line) in lines.enumerate() {
            if i > 0 {
                normalized.push('\n');
            }
            if let Some((level, _, heading)) = markdown::split_atx_heading(line) {
                let name = focus::normalize_heading_label(heading);
                let name = name.trim_end_matches(':').to_lowercase();
                plain_wrapper = i == 0
                    && level == owner + 1
                    && matches!(name.as_str(), "exception" | "exceptions");
                normalized.extend(std::iter::repeat_n('#', level.into()));
                normalized.push_str(&name);
            } else {
                let line = line
                    .strip_prefix("- ")
                    .or_else(|| line.strip_prefix("* "))
                    .unwrap_or(line);
                normalized.push_str(&focus::markdown_visible_text_cow(line).to_lowercase());
            }
        }
        // A generic wrapper adds no scope to a single self-contained
        // "Except ..." clause. "Only for ..." can mean the opposite under
        // such a heading and must keep its original attachment.
        if plain_wrapper {
            if let Some((_, clause)) = normalized.split_once('\n') {
                if let Some(exception) = Self::explicit(clause) {
                    return exception;
                }
            }
        }
        Self::Section(normalized)
    }

    fn explicit(text: &str) -> Option<Self> {
        starts(text, &["except ", "except:", "excludes "])
            .then(|| Self::Except(focus::markdown_visible_text_cow(text).to_lowercase()))
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Heading {
    name: String,
    qualifications: Vec<Qualification>,
}

impl Heading {
    fn new(name: String) -> Self {
        Self {
            name,
            qualifications: Vec::new(),
        }
    }
}

#[derive(Debug, Hash, PartialEq, Eq)]
pub(crate) struct Key {
    section: Rc<[Heading]>,
    context: String,
    subject: String,
    predicate: String,
    pub(crate) kind: ClaimKind,
}

impl Key {
    pub(super) fn answers(
        &self,
        request: &focus::vocabulary::Request,
        sibling_prompt: bool,
    ) -> bool {
        self.kind == ClaimKind::Quantity
            && request.matches_rule(
                &self.subject,
                &self.predicate,
                &self.context,
                self.section
                    .iter()
                    .rev()
                    .map(|heading| heading.name.as_str()),
                sibling_prompt,
            )
    }
}

// Rank only eligible conflicts. Both witnesses share this key. Prefer a
// complete first question over scattered terms, then use the full query
// and finally the headings to distinguish otherwise identical statements.
pub(crate) fn ranker<'a>(
    query: &str,
    terms: &'a [String],
) -> impl Fn(&Key) -> (bool, bool, usize, usize) + 'a {
    let measured = focus::vocabulary::Request::new(query);
    let index = focus::QueryTermIndex::new(terms);
    let mut primary = HashSet::new();
    if let Some((first, _)) = focus::question_clauses(query) {
        focus::for_each_term_span(first, |_, _, word| {
            if let Some(id) = index.lookup(word) {
                primary.insert(id);
            }
        });
    }
    move |key| {
        if terms.is_empty() {
            return (false, false, 0, 0);
        }
        let mut hits = HashSet::new();
        let count = |text: &str, hits: &mut HashSet<usize>| {
            focus::for_each_term_span(text, |_, _, word| {
                if let Some(id) = index.lookup(word) {
                    hits.insert(id);
                }
            });
        };
        count(&key.subject, &mut hits);
        count(&key.predicate, &mut hits);
        let complete = primary.len() >= 2 && primary.is_subset(&hits);
        let statement = hits.len();
        for heading in &key.section[..] {
            count(&heading.name, &mut hits);
        }
        (
            measured.as_ref().is_some_and(|r| key.answers(r, false)),
            complete,
            statement,
            hits.len(),
        )
    }
}

pub(crate) struct Assertion {
    pub(crate) key: Key,
    pub(crate) value: u64,
    pub(crate) span: [usize; 2],
    exception: Option<[usize; 2]>,
}

// Assign each exception subtree to its nearest enclosing heading. The same
// ownership governs what we display and which claims share the same scope.
// Positions can be section indices (projection) or byte offsets (comparison).
pub(super) fn exception_ranges<'a>(
    headings: impl Iterator<Item = (usize, u8, &'a str)>,
    end: usize,
) -> std::collections::HashMap<usize, Vec<Range<usize>>> {
    let mut stack = Vec::<(u8, usize, Option<usize>)>::new();
    let mut ranges = std::collections::HashMap::<usize, Vec<_>>::new();
    for (start, level, label) in headings.chain(std::iter::once((end, 0, ""))) {
        while let Some(&(prior, offset, owner)) = stack.last() {
            if prior < level {
                break;
            }
            stack.pop();
            if let Some(parent) = owner {
                ranges.entry(parent).or_default().push(offset..start);
            }
        }
        let owner = stack.last().and_then(|&(_, parent, _)| {
            let label = label.trim_end_matches(':').to_ascii_lowercase();
            let noun = [" for ", " — ", " – "]
                .iter()
                .find_map(|sep| label.split_once(sep).map(|(name, _)| name))
                .unwrap_or(&label);
            matches!(
                noun,
                "special cases"
                    | "exception"
                    | "exceptions"
                    | "exclusion"
                    | "exclusions"
                    | "exemption"
                    | "exemptions"
            )
            .then_some(parent)
        });
        stack.push((level, start, owner));
    }
    ranges
}

fn starts(text: &str, cues: &[&str]) -> bool {
    text.len() <= 256
        && !text.contains('\n')
        && cues.iter().any(|cue| {
            text.get(..cue.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(cue))
        })
}

pub(super) fn scope_label(text: &str) -> bool {
    location_restriction(text)
        || (text.ends_with(':') && starts(text, &["for ", "if ", "when ", "unless ", "only "]))
        || (starts(text, &["for "]) && text.to_ascii_lowercase().ends_with(" only."))
        || edition::declared_version(text).is_some()
}

pub(super) fn caveat(text: &str) -> bool {
    location_restriction(text)
        || starts(
            text,
            &[
                "except ",
                "except:",
                "exception:",
                "excludes ",
                "unless ",
                "only if ",
                "only when ",
                "only for ",
                "provided that ",
                "this does not apply ",
            ],
        )
}

// The scope must agree, including which way a gate points. "Only if" is
// necessary, whereas "if" alone does not assert necessity.
fn scope(text: &str) -> (&str, &str) {
    if let Some((lead, body)) = text.split_once(", ") {
        if let Some(guard) = lead
            .strip_prefix("if ")
            .or_else(|| lead.strip_prefix("when "))
        {
            return (body, guard);
        }
    }
    if !text.contains(" only ") && !text.contains(" even ") {
        if let Some(pair) = text
            .split_once(" if ")
            .or_else(|| text.split_once(" when "))
        {
            return pair;
        }
    }
    (text, "")
}

// Match an entire auxiliary phrase. A waiver of an obligation is not a ban.
fn permission(text: &str) -> Option<(&str, &str, bool)> {
    for (phrase, allowed) in [
        (" are not permitted to ", false),
        (" is not permitted to ", false),
        (" are not allowed to ", false),
        (" is not allowed to ", false),
        (" are permitted to ", true),
        (" is permitted to ", true),
        (" are allowed to ", true),
        (" is allowed to ", true),
        (" cannot ", false),
        (" can't ", false),
        (" can not ", false),
        (" may not ", false),
        (" can ", true),
        (" may ", true),
    ] {
        if let Some((subject, action)) = text.split_once(phrase) {
            if action.starts_with("only ") || action.starts_with("not ") {
                return None;
            }
            return Some((subject, action, allowed));
        }
    }
    None
}

type Comparison = (ClaimKind, String, String, u64);

fn relation(text: &str) -> Option<Comparison> {
    use ClaimKind::*;
    let flag = |kind, subject: &str, predicate: &str, value: bool| {
        (
            kind,
            subject.to_owned(),
            predicate.to_owned(),
            u64::from(value),
        )
    };
    let permission = permission(text);
    // A number in the subject identifies the group. Keep it in the key
    // instead of treating "Tier 2 members" as a numeric limit.
    if text.bytes().any(|c| c.is_ascii_digit())
        && permission.is_none_or(|(_, action, _)| action.bytes().any(|c| c.is_ascii_digit()))
    {
        return quantity(text);
    }
    if let Some((subject, action, allowed)) = permission {
        if allowed {
            for (gate, relation, included) in [
                (" only with ", "with", true),
                (" even without ", "with", false),
                (" without ", "with", false),
                (" unless ", "when", false),
                (" even when ", "when", true),
                (" even if ", "when", true),
                (" except for ", "for", false),
                (" including ", "for", true),
            ] {
                if let Some((verb, object)) = action.split_once(gate) {
                    return Some(flag(
                        Condition,
                        subject,
                        &format!("{verb} {relation} {object}"),
                        included,
                    ));
                }
            }
        }
        return Some(flag(Polarity, subject, action, allowed));
    }
    for (phrase, required) in [
        (" do not require ", false),
        (" does not require ", false),
        (" require ", true),
        (" requires ", true),
        (" excludes ", false),
        (" includes ", true),
        (" exclude ", false),
        (" include ", true),
    ] {
        if let Some((subject, object)) = text.split_once(phrase) {
            let verb = if phrase.contains("require") {
                "require"
            } else {
                "include"
            };
            return Some(flag(
                Condition,
                subject,
                &format!("{verb} {object}"),
                required,
            ));
        }
    }
    for verb in [" is ", " are ", " must "] {
        if let Some((subject, rest)) = text.split_once(verb) {
            if matches!(
                rest,
                "allowed"
                    | "permitted"
                    | "not allowed"
                    | "not permitted"
                    | "prohibited"
                    | "forbidden"
            ) {
                return Some(flag(
                    Polarity,
                    subject,
                    " permitted",
                    matches!(rest, "allowed" | "permitted"),
                ));
            }
            if matches!(rest, "required" | "mandatory" | "not required" | "optional") {
                let required = matches!(rest, "mandatory" | "required");
                if let Some(noun) = subject.strip_prefix("no ") {
                    return required.then(|| flag(Condition, noun, "required", false));
                }
                let noun = subject
                    .strip_prefix("a ")
                    .or_else(|| subject.strip_prefix("an "))
                    .unwrap_or(subject);
                return Some(flag(Condition, noun, "required", required));
            }
            let action = rest.strip_prefix("not ").unwrap_or(rest);
            if action.starts_with("only ") || action.split_whitespace().any(|w| w == "not") {
                return None;
            }
            return Some(flag(
                Polarity,
                subject,
                &format!("{verb}{action}"),
                rest == action,
            ));
        }
    }
    None
}

// Preserve all text around exactly one integer, including its unit, any
// comparator and the event that starts a clock. No date, ID or range math.
fn quantity(text: &str) -> Option<Comparison> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let end = start + text[start..].bytes().take_while(u8::is_ascii_digit).count();
    let before = &text[..start];
    let after = &text[end..];
    if after.bytes().any(|c| c.is_ascii_digit()) {
        return None;
    }
    let value = text[start..end].parse().ok()?;
    if (before.contains(" only ") || before.contains(" required for "))
        && (after.is_empty() || after.starts_with(' '))
    {
        let prefix = before.strip_suffix('$').unwrap_or(before);
        if [
            " over ",
            " under ",
            " at least ",
            " more than ",
            " less than ",
        ]
        .iter()
        .any(|op| prefix.ends_with(op))
        {
            return Some((
                ClaimKind::Condition,
                before.to_owned(),
                after.to_owned(),
                value,
            ));
        }
    }
    let subject = before.strip_suffix(' ')?;
    let suffix = if let Some(percent) = after.strip_prefix('%') {
        if !percent.is_empty() && !percent.starts_with(' ') {
            return None;
        }
        format!("percent{percent}")
    } else {
        let suffix = after.strip_prefix(' ')?;
        let unit = suffix.split_whitespace().next()?;
        let singular = unit.strip_suffix('s').unwrap_or(unit);
        if matches!(
            singular,
            "day"
                | "hour"
                | "minute"
                | "second"
                | "week"
                | "month"
                | "year"
                | "byte"
                | "request"
                | "item"
                | "file"
        ) {
            format!("{singular}{}", &suffix[unit.len()..])
        } else if matches!(unit, "kb" | "mb" | "gb" | "percent") {
            suffix.to_owned()
        } else {
            return None;
        }
    };
    let mut prefix = subject.to_owned();
    let mut tail = suffix;
    for verb in [
        " are limited to",
        " is limited to",
        " must not exceed",
        " cannot exceed",
    ] {
        if let Some(noun) = subject.strip_suffix(verb) {
            prefix = format!("{noun} limited to");
            break;
        }
    }
    if let Some(verb) = subject
        .strip_suffix(" after")
        .filter(|s| s.ends_with(" expire") || s.ends_with(" expires"))
    {
        prefix = format!("{verb} in");
    }
    if subject == "you have" {
        if let Some((unit, action)) = tail.split_once(" to ") {
            if !unit.contains(' ') {
                prefix = format!("{action} within");
                tail = unit.to_owned();
            }
        }
    }
    // Passive deadlines keep the same object and clock as the active form.
    if let Some(action) = prefix.strip_suffix(" within") {
        if let Some((noun, participle)) = action.split_once(" must be ") {
            let verb = match participle {
                "filed" => Some("file"),
                "submitted" => Some("submit"),
                "requested" => Some("request"),
                "returned" => Some("return"),
                _ => None,
            };
            if let Some(verb) = verb {
                prefix = format!("{verb} {noun} within");
            }
        } else if let Some((verb, noun)) = action.split_once(" a ") {
            if !verb.contains(' ') && !noun.contains(' ') && !noun.ends_with(['s', 'y', 'x']) {
                prefix = format!("{verb} {noun}s within");
            }
        }
    }
    Some((ClaimKind::Quantity, prefix, tail, value))
}

fn sentences(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut start = 0;
    text.match_indices(['.', '?', '!'])
        .map(|(i, _)| i + 1)
        .filter(|&end| text[end..].starts_with(char::is_whitespace))
        .chain(std::iter::once(text.len()))
        .map(move |end| {
            let raw = &text[start..end];
            start = end;
            end - raw.trim_start().len()..end
        })
}

// A single complete statement per span. Never flatten nested examples,
// quotes, code, strikethrough, tables or pasted link destinations into prose.
pub(crate) fn visit(content: &str, title: Option<&str>, emit: impl FnMut(Assertion)) {
    visit_evidence(content, title, emit, |_, _, _| {});
}

fn visit_evidence(
    content: &str,
    title: Option<&str>,
    mut emit: impl FnMut(Assertion),
    mut prose: impl FnMut(&[Heading], &str, [usize; 2]),
) {
    let body = edition::after_page_title(content, title).unwrap_or(content);
    let base = content.len() - body.len();
    let mut path = Vec::<Heading>::new();
    let mut section: Rc<[Heading]> = Rc::default();
    let blocks = Parser::new_ext(body, cmark::options())
        .into_offset_iter()
        .filter_map({
            let mut depth = 0usize;
            move |(event, range)| match event {
                Event::Start(tag) => {
                    depth += 1;
                    (depth == 1 || (depth == 2 && matches!(tag, Tag::Item))).then_some((tag, range))
                }
                Event::End(_) => {
                    depth -= 1;
                    None
                }
                _ => None,
            }
        })
        .collect::<Vec<_>>();
    let headings = blocks
        .iter()
        .filter_map(|(tag, range)| {
            if !matches!(tag, Tag::Heading { .. }) {
                return None;
            }
            let (level, _, name) = markdown::split_atx_heading(body[range.clone()].trim_end())?;
            Some((range.start, level, focus::normalize_heading_label(name)))
        })
        .collect::<Vec<_>>();
    let scopes = exception_ranges(
        headings
            .iter()
            .map(|(i, level, name)| (*i, *level, name.as_str())),
        body.len(),
    );
    // Offsets are evidence, never part of the comparison key. A heading
    // alone (or a collapsed label) cannot stand in for the qualification.
    let mut exceptions = Vec::new();
    let mut label = "";
    for (index, (tag, range)) in blocks.iter().enumerate() {
        let raw = body[range.clone()].trim_end();
        let lead = std::mem::take(&mut label);
        if let Tag::Heading { .. } = tag {
            section = Rc::default();
            let Some((level, _, heading)) = markdown::split_atx_heading(raw) else {
                path.clear();
                continue;
            };
            path.truncate(level as usize - 1);
            exceptions.truncate(path.len());
            let name = focus::normalize_heading_label(heading);
            if name.is_empty() || path.len() + 1 != level as usize {
                path.clear();
                continue;
            }
            let mut component = Heading::new(edition::normalize(&name).to_lowercase());
            if let Some(qualifiers) = scopes.get(&range.start) {
                component.qualifications.extend(
                    qualifiers
                        .iter()
                        .map(|scope| Qualification::subtree(&body[scope.clone()], level)),
                );
                component.qualifications.sort_unstable();
            }
            exceptions.push(scopes.get(&range.start).and_then(|ranges| {
                ranges
                    .iter()
                    .find_map(|range| support::headed_exception(body, base, range.clone(), &blocks))
            }));
            path.push(component);
            let mut labels: Vec<_> = edition::title_markers(title.unwrap_or_default())
                .into_iter()
                .map(Heading::new)
                .collect();
            if base != 0 {
                labels.push(Heading::new(
                    edition::normalize(title.unwrap_or_default()).to_lowercase(),
                ));
            }
            labels.extend_from_slice(&path);
            section = Rc::from(labels);
            continue;
        }
        if section.is_empty() {
            continue;
        }
        let (raw, offset) = match tag {
            Tag::Paragraph => (raw, base + range.start),
            Tag::Item if !raw.contains('\n') => {
                let Some((marker, rest)) = raw.split_once(' ') else {
                    continue;
                };
                if !matches!(marker, "-" | "*" | "+")
                    && !marker
                        .strip_suffix('.')
                        .is_some_and(|n| n.parse::<u32>().is_ok())
                {
                    continue;
                }
                let item = rest.trim_start();
                (item, base + range.start + raw.len() - item.len())
            }
            _ => continue,
        };
        if scope_label(raw) {
            label = raw;
            // A location restriction may itself assert a permission or ban.
            if !location_restriction(raw) {
                continue;
            }
        }
        let next = blocks.get(index + 1).and_then(|(tag, range)| {
            let raw = body[range.clone()].trim_end();
            (matches!(tag, Tag::Paragraph) && caveat(raw)).then_some((raw, base + range.start))
        });
        for sentence in sentences(raw) {
            let source = &raw[sentence.clone()];
            if source.len() > 2048
                || !source.starts_with(char::is_alphabetic)
                || source.contains(['[', ']', '`', '<', '>', '?', '|', '~', ';', ':', '"'])
            {
                continue;
            }
            let visible = if source.contains('*') {
                let text = focus::markdown_visible_text_cow(source);
                if text.contains('*') {
                    continue;
                }
                text
            } else {
                std::borrow::Cow::Borrowed(source)
            };
            let lower = visible
                .trim_end_matches('.')
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .replace('’', "'")
                .to_lowercase();
            let span = [offset + sentence.start, offset + sentence.end];
            prose(&section, &lower, span);
            let (clause, guard) = scope(&lower);
            let Some((kind, subject, predicate, value)) = relation(clause) else {
                continue;
            };
            let mut context = format!("{lead}\n{guard}\n");
            let rest = raw[sentence.end..].trim_start();
            let mut statement_section = section.clone();
            let following = if rest.is_empty() {
                next
            } else {
                // An explicit condition qualifies this sentence. Separate
                // exclusion notices ("Excludes transfers.") can still
                // leave the main rule applicable to the same audience.
                (location_restriction(rest)
                    || starts(
                        rest,
                        &[
                            "except ",
                            "except:",
                            "excludes all ",
                            "excludes any ",
                            "only for ",
                            "only if ",
                            "only when ",
                            "unless ",
                            "provided that ",
                        ],
                    ))
                .then_some((rest, offset + raw.len() - rest.len()))
            };
            let mut exception = exceptions.iter().rev().copied().flatten().next();
            if let Some((extra, start)) = following {
                if let Some(explicit) = Qualification::explicit(extra) {
                    if support::substantive(extra) {
                        exception = Some([start, start + extra.len()]);
                    }
                    // Qualify only this sentence, never its siblings or descendants.
                    let local = &mut Rc::make_mut(&mut statement_section)[section.len() - 1];
                    local.qualifications.push(explicit);
                    local.qualifications.sort_unstable();
                } else {
                    context.push_str(extra);
                }
            }
            emit(Assertion {
                key: Key {
                    section: statement_section,
                    context,
                    subject,
                    predicate,
                    kind,
                },
                value,
                span,
                exception,
            });
        }
    }
}
