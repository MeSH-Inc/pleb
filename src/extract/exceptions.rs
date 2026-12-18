//! Exception and scope cues in rendered Markdown. A focused reply keeps
//! these blocks with the rule they qualify.
use super::edition;
use std::ops::Range;

// Assign each exception subtree to its nearest enclosing heading. Positions
// are section indices.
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
