//! English evidence in rendered Markdown. Use the existing Markdown parser for
//! block boundaries. Only compare explicit statements with an intact heading
//! path and an exact subject, action and scope after a small set of rewrites.
use super::{cmark, edition, focus, markdown};
use pulldown_cmark::{Event, Parser, Tag};
use serde::Serialize;
use std::ops::Range;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKind {
    Quantity,
    Polarity,
    Condition,
}

#[derive(Debug, Hash, PartialEq, Eq)]
pub(crate) struct Key {
    section: Rc<[String]>,
    context: String,
    subject: String,
    predicate: String,
    pub(crate) kind: ClaimKind,
}

pub(crate) struct Assertion {
    pub(crate) key: Key,
    pub(crate) value: u64,
    pub(crate) span: [usize; 2],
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
    (text.ends_with(':') && starts(text, &["for ", "if ", "when ", "unless ", "only "]))
        || (starts(text, &["for "]) && text.to_ascii_lowercase().ends_with(" only."))
        || edition::declared_version(text).is_some()
}

pub(super) fn caveat(text: &str) -> bool {
    starts(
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
pub(crate) fn visit(content: &str, title: Option<&str>, mut emit: impl FnMut(Assertion)) {
    let body = edition::after_page_title(content, title).unwrap_or(content);
    let base = content.len() - body.len();
    let mut path = Vec::<String>::new();
    let mut section: Rc<[String]> = Rc::default();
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
    let mut blocks = blocks.into_iter().peekable();
    let mut label = "";
    while let Some((tag, range)) = blocks.next() {
        let raw = body[range.clone()].trim_end();
        let lead = std::mem::take(&mut label);
        if let Tag::Heading { .. } = tag {
            section = Rc::default();
            let Some((level, _, heading)) = markdown::split_atx_heading(raw) else {
                path.clear();
                continue;
            };
            path.truncate(level as usize - 1);
            let name = focus::normalize_heading_label(heading);
            if name.is_empty() || path.len() + 1 != level as usize {
                path.clear();
                continue;
            }
            // Conditions on a parent also qualify rules under its children.
            // Preserve scope-bearing heading suffixes, but ignore presentation
            // differences such as a trailing colon, emphasis or a bullet.
            let mut component = edition::normalize(&name).to_lowercase();
            if let Some(qualifiers) = scopes.get(&range.start) {
                for scope in qualifiers {
                    let text = body[scope.clone()]
                        .split(focus::COLLAPSED_PREFIX)
                        .next()
                        .unwrap_or_default();
                    for line in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
                        component.push('\n');
                        if let Some((level, _, heading)) = markdown::split_atx_heading(line) {
                            component.extend(std::iter::repeat_n('#', level.into()));
                            component.push_str(
                                &focus::normalize_heading_label(heading)
                                    .trim_end_matches(':')
                                    .to_lowercase(),
                            );
                        } else {
                            let prose = line
                                .strip_prefix("- ")
                                .or_else(|| line.strip_prefix("* "))
                                .unwrap_or(line);
                            component
                                .push_str(&focus::markdown_visible_text_cow(prose).to_lowercase());
                        }
                    }
                }
            }
            path.push(component);
            let mut labels = edition::title_markers(title.unwrap_or_default());
            if base != 0 {
                labels.push(edition::normalize(title.unwrap_or_default()).to_lowercase());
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
            continue;
        }
        let next = blocks.peek().and_then(|(tag, range)| {
            let raw = body[range.clone()].trim_end();
            (matches!(tag, Tag::Paragraph) && caveat(raw)).then_some(raw)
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
            let (clause, guard) = scope(&lower);
            let Some((kind, subject, predicate, value)) = relation(clause) else {
                continue;
            };
            let mut context = format!("{lead}\n{guard}\n");
            let rest = raw[sentence.end..].trim_start();
            if rest.is_empty() {
                if let Some(extra) = next {
                    context.push_str(extra);
                }
            } else if starts(
                rest,
                &[
                    "only for ",
                    "only if ",
                    "only when ",
                    "unless ",
                    "provided that ",
                ],
            ) {
                context.push_str(rest);
            }
            emit(Assertion {
                key: Key {
                    section: section.clone(),
                    context,
                    subject,
                    predicate,
                    kind,
                },
                value,
                span: [offset + sentence.start, offset + sentence.end],
            });
        }
    }
}
