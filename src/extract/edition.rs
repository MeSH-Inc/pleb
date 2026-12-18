//! Compare explicit calendar labels without interpreting publication metadata,
//! relative dates or locale-dependent numeric dates. Preserve source bytes.
use crate::search::providers::{calendar_date, english_month};
use std::borrow::Cow;
use std::ops::Range;

// Only explicit vN[.N...] labels. Years, dates and ordinary decimals have
// other meanings. Never infer an edition from a URL or the highest number.
pub(super) fn numbered_version(token: &str) -> bool {
    token.strip_prefix(['v', 'V']).is_some_and(|version| {
        version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    })
}

pub(super) fn versions(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.' | '-' | '+'))
        .map(|s| s.trim_end_matches('.'))
        .filter(|s| numbered_version(s))
}

/// Only an explicit, self-contained edition declaration. A reference to
/// the newer rules in ordinary prose cannot identify this page's edition.
pub(super) fn declared_version(text: &str) -> Option<&str> {
    let trimmed = text.trim().trim_end_matches('.');
    let mut words = trimmed.split_whitespace();
    let label = words.next()?.trim_end_matches(':');
    let version = if label.eq_ignore_ascii_case("edition") || label.eq_ignore_ascii_case("version")
    {
        words.next()?
    } else if label.eq_ignore_ascii_case("applies") && words.next()?.eq_ignore_ascii_case("to") {
        let version = words.next()?;
        if !words.next()?.eq_ignore_ascii_case("only") {
            return None;
        }
        version
    } else {
        return None;
    };
    (words.next().is_none() && numbered_version(version)).then_some(version)
}

/// A comparable trailing version on an otherwise identical inventory
/// label. A URL path or a bare number is never a version declaration.
pub(crate) fn inventory_version(label: &str) -> Option<(&str, Vec<u32>)> {
    let (stem, token) = label.rsplit_once(char::is_whitespace)?;
    if stem.is_empty() || !numbered_version(token) || versions(stem).next().is_some() {
        return None;
    }
    let parts = token[1..]
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    Some((stem, parts))
}

/// HTML conversion can prepend the document title as another level-one
/// heading. Recognize that exact prefix only when immediately followed by
/// the article heading. Never skip an introduction to reach a later section.
pub(crate) fn after_page_title<'a>(text: &'a str, title: Option<&str>) -> Option<&'a str> {
    let (first, tail) = text.split_once('\n')?;
    let body = tail.trim_start();
    (body.starts_with("# ") && first.strip_prefix("# ")? == super::escape_md_link_brackets(title?))
        .then_some(body)
}

// A title such as “Returns | 2024-04-01 | Publisher” may be deduplicated
// against a plain “Returns” heading. Preserve the edition for peer grouping.
pub(crate) fn title_markers(title: &str) -> Vec<String> {
    versions(title)
        .map(str::to_ascii_lowercase)
        .chain(dates(title).map(|(_, date)| date))
        .collect()
}

fn digits(text: &str, len: usize) -> Option<u32> {
    if text.len() != len || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn year(text: &str) -> Option<u32> {
    digits(text, 4).filter(|&n| n != 0)
}

fn iso_month(text: &str) -> bool {
    text.split_once('-')
        .is_some_and(|(y, m)| year(y).is_some() && matches!(digits(m, 2), Some(1..=12)))
}

fn clean(word: &str) -> &str {
    word.trim_matches([
        '.', ',', ':', ';', '!', '?', '"', '\'', '(', ')', '[', ']', '`',
    ])
}

// Yield the exact span and a comparison key at its printed precision. Consume
// the whole day first so “1 April 2025” cannot also match “April 2025”.
pub(super) fn dates(text: &str) -> impl Iterator<Item = (Range<usize>, String)> + '_ {
    let mut words = text.split_whitespace().map(clean);
    let mut previous = "";
    std::iter::from_fn(move || {
        while let Some(first) = words.next() {
            let prior = previous;
            previous = first;
            let mut look = words.clone();
            let second = look.next().unwrap_or_default();
            let third = look.next().unwrap_or_default();
            let mut last = first;
            let normalized = if crate::search::is_iso_date(first) || iso_month(first) {
                first.to_owned()
            } else if let Some((m, day, y)) = year(third).and_then(|y| {
                english_month(first)
                    .map(|m| (m, second, y))
                    .or_else(|| english_month(second).map(|m| (m, first, y)))
            }) {
                let Some(d) = digits(day, 1).or_else(|| digits(day, 2)) else {
                    continue;
                };
                if !calendar_date(y.into(), m, d) {
                    continue;
                }
                words.next();
                last = words.next()?;
                format!("{y:04}-{m:02}-{d:02}")
            } else if let Some((m, y)) =
                year(second).and_then(|y| english_month(first).map(|m| (m, y)))
            {
                if prior.parse::<u32>().is_ok() {
                    continue;
                }
                last = words.next()?;
                format!("{y:04}-{m:02}")
            } else if year(first).is_some()
                && (prior.eq_ignore_ascii_case("edition") || second.eq_ignore_ascii_case("edition"))
                && prior.parse::<u32>().is_err()
                && english_month(prior).is_none()
            {
                first.to_owned()
            } else {
                continue;
            };
            previous = last;
            let start = first.as_ptr() as usize - text.as_ptr() as usize;
            let end = last.as_ptr() as usize - text.as_ptr() as usize + last.len();
            return Some((start..end, normalized));
        }
        None
    })
}

pub(crate) fn normalize(text: &str) -> Cow<'_, str> {
    let mut output = String::new();
    let mut start = 0;
    for (span, key) in dates(text) {
        if text[span.clone()] != key {
            output.push_str(&text[start..span.start]);
            output.push_str(&key);
            start = span.end;
        }
    }
    if start == 0 {
        Cow::Borrowed(text)
    } else {
        output.push_str(&text[start..]);
        Cow::Owned(output)
    }
}

pub(super) fn unique_date(text: &str) -> Option<String> {
    let mut labels = dates(text);
    let (_, first) = labels.next()?;
    labels.all(|(_, other)| other == first).then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_version_requires_one_explicit_trailing_label() {
        assert_eq!(
            inventory_version("Queue V2.10"),
            Some(("Queue", vec![2, 10]))
        );
        for text in [
            "Queue 2025",
            "Queue 1.2",
            "Queue v2 to v3",
            "Queue v4-beta",
            "v3",
            "Queue /v4",
            "Queue v4294967296",
        ] {
            assert_eq!(inventory_version(text), None, "{text}");
        }
    }

    #[test]
    fn dates_validate_the_calendar_and_keep_their_precision() {
        for (text, expected) in [
            ("Référence (Feb 29, 2024)", "Référence (2024-02-29)"),
            ("April 1, 2025 or 1 APR 2025?", "2025-04-01 or 2025-04-01?"),
            ("April 2025 edition", "2025-04 edition"),
        ] {
            assert_eq!(normalize(text), expected);
        }
        assert_eq!(unique_date("2025 edition").as_deref(), Some("2025"));
        assert_eq!(unique_date("edition: 2025").as_deref(), Some("2025"));
        for text in [
            "29 February 2023 edition",
            "2025-02-29",
            "2025-13",
            "04/03/2025",
            "2025 items",
            "2024-01-01 vs 2025-01-01",
        ] {
            assert_eq!(unique_date(text), None, "{text}");
        }
    }
}
