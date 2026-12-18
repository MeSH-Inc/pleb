//! Advisory comparison of peer sources. Never vote, resolve authority, change
//! ranking, or merge text across pages. Only compare the first prose assertion
//! under an identical printed heading path. Keep each page's own qualifications.
use crate::extract::{edition, focus, markdown};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKind {
    Quantity,
    Polarity,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ClaimConflict {
    pub peer_index: usize,
    pub kind: ClaimKind,
}

impl ClaimConflict {
    pub fn cue(self) -> String {
        let peer = self.peer_index + 1;
        format!("Possible claim conflict with source #{peer}. Check both statements and their exceptions before citing.")
    }
}

#[derive(Debug, Hash, PartialEq, Eq)]
struct Key {
    title_markers: Vec<String>,
    headings: Vec<String>,
    before: String,
    after: String,
    kind: ClaimKind,
}

// Deliberately narrow. Numbers in dates, IDs, ranges and conditions with
// multiple quantities must not become an inferred contradiction.
fn assertion(content: &str, title: Option<&str>) -> Option<(Key, String)> {
    let article = edition::after_page_title(content, title);
    let mut lines = article
        .unwrap_or(content)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .peekable();
    let mut headings = Vec::new();
    while let Some((level, _, label)) = lines.peek().and_then(|s| markdown::split_atx_heading(s)) {
        if level as usize != headings.len() + 1 {
            return None;
        }
        let label = focus::normalize_heading_label(label);
        if label.is_empty() {
            return None;
        }
        headings.push(edition::normalize(&label).to_lowercase());
        lines.next();
    }
    if headings.is_empty() {
        return None;
    }
    if article.is_some() {
        headings.insert(0, edition::normalize(title?).to_lowercase());
    }
    let line = lines.next()?;
    if !line.starts_with(char::is_alphabetic) {
        return None;
    }
    let sentence = line
        .split_once(". ")
        .map_or(line, |(first, _)| first)
        .trim_end_matches('.');
    if sentence.contains(['[', ']', '`', '<', '>', '?', '|']) {
        return None;
    }
    if sentence.len() > 2048 {
        return None;
    }
    let lower = sentence.to_lowercase();
    let words: Vec<_> = lower.split_whitespace().collect();
    let key = |before: usize, after: usize, kind| Key {
        title_markers: edition::title_markers(title.unwrap_or_default()),
        headings,
        before: words[..before].join(" "),
        after: words[after..].join(" "),
        kind,
    };
    if let Some(index) = words
        .iter()
        .position(|s| s.contains(|c: char| c.is_ascii_digit()))
    {
        let number = words[index];
        let value = number.strip_suffix('%').unwrap_or(number);
        if index == 0
            || !value.bytes().all(|b| b.is_ascii_digit())
            || words[index + 1..]
                .iter()
                .any(|s| s.contains(|c: char| c.is_ascii_digit()))
        {
            return None;
        }
        let mut k = key(index, index + 1, ClaimKind::Quantity);
        if number.ends_with('%') {
            k.after.insert(0, '%');
        } else if !matches!(
            words.get(index + 1).copied()?,
            "days"
                | "hours"
                | "minutes"
                | "seconds"
                | "weeks"
                | "months"
                | "years"
                | "bytes"
                | "kb"
                | "mb"
                | "gb"
                | "requests"
                | "items"
                | "files"
                | "percent"
        ) {
            return None;
        }
        return Some((k, value.parse::<u64>().ok()?.to_string()));
    }
    let i = words
        .iter()
        .position(|s| matches!(*s, "is" | "are" | "may" | "can" | "must"))?;
    let negated = words.get(i + 1) == Some(&"not");
    let rest = i + 1 + usize::from(negated);
    if i == 0 || rest >= words.len() || words[rest..].contains(&"not") {
        return None;
    }
    Some((key(i + 1, rest, ClaimKind::Polarity), negated.to_string()))
}

/// One witness per row keeps the payload linear even for large batches.
/// Indices are positions in the original response, including failed rows.
pub(crate) fn compare<'a>(
    pages: impl Iterator<Item = (usize, &'a str, &'a str, Option<&'a str>)>,
) -> HashMap<usize, ClaimConflict> {
    let mut groups = HashMap::<Key, Vec<_>>::new();
    for (index, url, content, title) in pages {
        if let Some((key, value)) = assertion(content, title) {
            let Ok(url) = url::Url::parse(url) else {
                continue;
            };
            let url = crate::extract::url::normalize_crawl_url(&url);
            groups.entry(key).or_default().push((index, url, value));
        }
    }
    let mut flags = HashMap::new();
    for (key, group) in groups {
        // Concurrent fetch completion order is not presentation order.
        let first = group.iter().min_by_key(|row| row.0).unwrap();
        let Some(other) = group
            .iter()
            .filter(|(_, url, v)| *url != first.1 && *v != first.2)
            .min_by_key(|row| row.0)
        else {
            continue;
        };
        for (index, url, value) in &group {
            let peer = if *value == first.2 { other } else { first };
            if *url != peer.1 {
                flags.insert(
                    *index,
                    ClaimConflict {
                        peer_index: peer.0,
                        kind: key.kind,
                    },
                );
            }
        }
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_only_distinct_peers_and_keep_indexes_across_completion_orders() {
        let a = (
            0,
            "https://a.example/p",
            "# Returns\n\nClaims expire in 30 days.",
            None,
        );
        let b = (
            2,
            "https://b.example/p",
            "# Returns\n\nClaims expire in 14 days.",
            None,
        );
        let c = (3, "https://c.example/p", b.2, None);
        for items in [[a, b, c], [c, b, a]] {
            let flags = compare(items.into_iter());
            assert_eq!(flags.len(), 3);
            assert_eq!(flags[&0].peer_index, 2);
            assert_eq!(flags[&2].peer_index, 0);
            assert_eq!(flags[&3].peer_index, 0);
        }
        let alias = (2, "https://a.example/p#archived", b.2, None);
        assert!(compare([a, alias].into_iter()).is_empty());
    }

    #[test]
    fn titles_can_identify_edition_even_when_absent_from_the_excerpt() {
        let a = (
            0,
            "https://a.example/p",
            "# Returns\n\nClaims expire in 30 days.",
            Some("Returns | v2"),
        );
        let b = (
            1,
            "https://b.example/p",
            "# Returns\n\nClaims expire in 14 days.",
            Some("Returns | v1"),
        );
        assert!(compare([a, b].into_iter()).is_empty());
        let same = (b.0, b.1, b.2, Some("Returns | V2"));
        assert_eq!(compare([a, same].into_iter()).len(), 2);
    }

    #[test]
    fn conditions_units_and_edition_markers_stay_bound_to_their_claims() {
        let base = (
            0,
            "https://a.example/p",
            "# Policy v2\n\nClaims expire in 30 days.",
            None,
        );
        for text in [
            "# Policy v2\n\nClaims expire in 030 days.",
            "# Policy v2\n\nClaims expire in 24 hours.",
            "# Policy v2\n\nClaims expire in 14 days for online purchases.",
            "# Policy v2\n\nClaims expire in 7 days for orders over 25 dollars.",
            "# Policy v1\n\nClaims expire in 14 days.",
            "# Policy v2\n\n## UK\n\nClaims expire in 14 days.",
            "# Policy v2\n\n```\nClaims expire in 14 days.\n```",
        ] {
            assert!(
                compare([base, (1, "https://b.example/p", text, None)].into_iter()).is_empty(),
                "{text}"
            );
        }
    }
}
