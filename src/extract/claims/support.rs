//! Excerpt-local witnesses for measured questions. These are neither an
//! assertion of truth nor an absence test. Keep all in-scope claims available
//! to the peer comparison even when only one example is shown per clause.
use super::{edition, focus, visit_evidence, ClaimKind, Key};
use focus::vocabulary::{duration, Request};
use pulldown_cmark::Tag;
use serde::Serialize;
use std::ops::Range;

type Span = [usize; 2];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SupportStatus {
    Supported,
    Partial,
    Unresolved,
}

#[derive(Debug, Clone, Serialize)]
pub struct FocusSupport {
    pub status: SupportStatus,
    /// One half-open byte range per requested clause, in question order.
    pub spans: Vec<Option<Span>>,
    #[serde(skip)]
    claims: Vec<Span>,
}

impl FocusSupport {
    pub(crate) fn supports_claim(&self, span: Span) -> bool {
        self.claims.binary_search(&span).is_ok()
    }
}

pub(super) fn substantive(text: &str) -> bool {
    let text = text.trim().trim_end_matches(['.', '…']).trim_end();
    !text.contains(['?', '？', '<', '>', '`', '[', '~'])
        && !text.is_empty()
        && !super::starts(text, &["see ", "read ", "consult ", "refer to "])
        && !matches!(
            text.to_ascii_lowercase().as_str(),
            "except" | "except for" | "excludes" | "tbd"
        )
}

pub(super) fn headed_exception(
    body: &str,
    base: usize,
    range: Range<usize>,
    blocks: &[(Tag<'_>, Range<usize>)],
) -> Option<Span> {
    let first = blocks.partition_point(|(_, pos)| pos.start < range.start);
    for (tag, pos) in blocks[first..]
        .iter()
        .take_while(|(_, pos)| pos.start < range.end)
    {
        if !matches!(tag, Tag::Paragraph | Tag::Item) {
            continue;
        }
        let line = body[pos.clone()].trim_end();
        let text = line.strip_prefix("- ").unwrap_or(line);
        if !text.contains('\n') && substantive(text) {
            let end = base + pos.start + line.len();
            return Some([end - text.len(), end]);
        }
    }
    None
}

fn period(text: &str) -> Option<&str> {
    text.split_whitespace()
        .zip(text.split_whitespace().skip(1))
        .find_map(|(word, next)| {
            (matches!(word, "per" | "each" | "every") && duration(next)).then_some(next)
        })
}

// Match the named event and its subject together. A heading may supply
// a location ("in Paris"), never the subject of a different expiry.
fn clock_terms(text: &str) -> Vec<String> {
    let mut words = focus::scoring_terms(text.trim_end_matches(" after"));
    for word in &mut words {
        if matches!(word.as_str(), "last" | "lasts" | "expires") {
            *word = "expire".to_owned();
        }
    }
    words
}

fn same_words(left: &[String], right: &[String]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let index = focus::QueryTermIndex::new(left);
    left.iter()
        .zip(right)
        .all(|(l, r)| index.lookup(l) == index.lookup(r))
}

enum Fact<'a> {
    Measured {
        request: Request,
        implicit: Option<Option<&'a str>>,
        per: Option<String>,
    },
    Clock(Vec<String>),
    Exception,
    Procedure(String),
    Permission(String),
    Changes(String),
    Unknown,
}

impl<'a> Fact<'a> {
    fn parse(clause: &str) -> Self {
        let lower = clause
            .trim()
            .trim_end_matches(['?', '？', '.'])
            .to_ascii_lowercase();
        let request = Request::new(clause);
        if !request.as_ref().is_some_and(Request::contextual)
            && (lower.starts_with("when ")
                || lower.starts_with("how long ") && lower.ends_with(" last"))
        {
            let scope = lower.split_once(" under ").filter(|(_, label)| {
                edition::numbered_version(label) || edition::unique_date(label).is_some()
            });
            let mut terms = clock_terms(scope.map_or(&lower, |(event, _)| event));
            if terms.first().is_some_and(|t| t == "long") {
                terms.remove(0);
            }
            if terms.len() > 1
                && terms
                    .iter()
                    .any(|t| matches!(t.as_str(), "due" | "expire" | "start" | "starts"))
            {
                return Self::Clock(terms);
            }
        }
        if let Some(request) = request {
            return Self::Measured {
                request,
                implicit: None,
                per: period(&lower).map(str::to_owned),
            };
        }
        if (lower.starts_with("who ") || lower.starts_with("which "))
            && (lower.ends_with(" exempt") || lower.ends_with(" excluded"))
        {
            return Self::Exception;
        }
        if let Some(action) = lower
            .strip_prefix("how can i ")
            .or_else(|| lower.strip_prefix("how do i "))
        {
            if !action.contains(' ') {
                return Self::Procedure(action.to_owned());
            }
        }
        if let Some(action) = lower
            .strip_prefix("can ")
            .or_else(|| lower.strip_prefix("may "))
        {
            return Self::Permission(action.to_owned());
        }
        if let Some(marker) = lower.strip_prefix("what changed under ") {
            if edition::numbered_version(marker) {
                return Self::Changes(marker.to_owned());
            }
        }
        Self::Unknown
    }

    fn answers(&mut self, key: &Key, source: &'a str, sentence: &str) -> bool {
        if let Self::Permission(action) = self {
            return matches!(key.kind, ClaimKind::Polarity | ClaimKind::Condition)
                && action
                    .strip_prefix(&key.subject)
                    .and_then(|s| s.strip_prefix(' '))
                    == Some(&key.predicate);
        }
        if key.kind != ClaimKind::Quantity {
            return false;
        }
        let unit = key.predicate.split_whitespace().next().unwrap_or_default();
        match self {
            Self::Measured {
                request,
                implicit,
                per,
            } => {
                if per
                    .as_deref()
                    .is_some_and(|expected| period(&key.predicate) != Some(expected))
                {
                    return false;
                }
                key.answers(request, false)
                    || request.direct_duration(&key.subject, unit)
                    || (key.answers(request, true)
                        && *implicit.get_or_insert_with(|| request.implicit_rule(source))
                            == Some(sentence))
            }
            Self::Clock(terms) if duration(unit) => {
                let statement = clock_terms(&key.subject);
                let Some((subject, scope)) = terms.split_at_checked(statement.len()) else {
                    return false;
                };
                same_words(subject, &statement)
                    && (scope.is_empty()
                        || key
                            .section
                            .iter()
                            .any(|heading| same_words(scope, &focus::scoring_terms(&heading.name))))
            }
            _ => false,
        }
    }
}

pub(in crate::extract) fn assess(
    query: &str,
    content: &str,
    title: Option<&str>,
    original: Option<&str>,
    ranked: bool,
) -> Option<FocusSupport> {
    if query.contains('"') || !focus::interrogative(query) {
        return None;
    }
    let mut facts = match focus::question_clauses(query) {
        Some((first, second)) => vec![Fact::parse(first), Fact::parse(second)],
        None if query.to_ascii_lowercase().contains(" and ") => return None,
        None => vec![Fact::parse(query)],
    };
    if !facts
        .iter()
        .any(|f| matches!(f, Fact::Measured { .. } | Fact::Clock(_)))
    {
        return None;
    }
    let mut spans = vec![None; facts.len()];
    let mut claims = Vec::new();
    if ranked {
        let visible = content.split(focus::COLLAPSED_PREFIX).next()?;
        let exception = facts.iter().position(|f| matches!(f, Fact::Exception));
        let prose = facts.iter().enumerate().find_map(|(i, fact)| match fact {
            Fact::Procedure(action) => Some((i, action.clone())),
            Fact::Changes(marker) => Some((i, format!("changes under {marker}"))),
            _ => None,
        });
        let mut detail = None;
        visit_evidence(
            visible,
            title,
            |fact| {
                let [start, end] = fact.span;
                for (i, question) in facts.iter_mut().enumerate() {
                    if question.answers(
                        &fact.key,
                        original.unwrap_or(content),
                        &content[start..end],
                    ) {
                        claims.push(fact.span);
                        if spans[i].is_none() {
                            spans[i] = Some(fact.span);
                            if let Some(j) = exception {
                                spans[j] = fact.exception;
                            }
                        }
                    }
                }
            },
            |path, text, span| {
                let Some((_, topic)) = &prose else { return };
                if detail.is_some() || !substantive(text) {
                    return;
                }
                let heading = &path.last().unwrap().name;
                let matches = if !topic.contains(' ') {
                    (heading == topic || heading.strip_suffix('s') == Some(topic.as_str()))
                        && text.split_whitespace().any(|s| s == topic)
                        && super::starts(text, &["send ", "file ", "submit ", "write ", "contact "])
                } else {
                    heading == topic
                };
                if matches {
                    detail = Some(span);
                }
            },
        );
        if let Some((i, _)) = prose {
            spans[i] = detail;
        }
    }
    let status = if spans.iter().all(Option::is_some) {
        SupportStatus::Supported
    } else if spans.iter().any(Option::is_some) {
        SupportStatus::Partial
    } else {
        SupportStatus::Unresolved
    };
    Some(FocusSupport {
        status,
        spans,
        claims,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use SupportStatus::*;

    const BOOKS: &str = "How many books can I renew and who is exempt?";

    fn evidence<'a>(query: &str, body: &'a str, status: SupportStatus) -> Vec<Option<&'a str>> {
        let result = assess(query, body, None, None, true).unwrap();
        assert_eq!(result.status, status, "{query}: {body}");
        result
            .spans
            .into_iter()
            .map(|span| span.map(|[start, end]| &body[start..end]))
            .collect()
    }

    #[test]
    fn context_meaning_keeps_the_booking_and_confirmation_clocks_separate() {
        let body = "# Desk rules\n\nDesk reservations expire after 10 minutes unless confirmed.\n\nDesk bookings last 4 hours.";
        for (query, rule) in [
            ("How long can I hold a desk?", "Desk bookings last 4 hours."),
            (
                "How long can I hold a desk before I pay?",
                "Desk reservations expire after 10 minutes unless confirmed.",
            ),
            (
                "How much time do I have to confirm my desk booking?",
                "Desk reservations expire after 10 minutes unless confirmed.",
            ),
        ] {
            assert_eq!(evidence(query, body, Supported), [Some(rule)]);
        }
        for query in [
            "How long is a desk held?",
            "How long does it take to reserve a desk?",
            "How long can I hold a desk key?",
        ] {
            evidence(query, body, Unresolved);
        }
        let meeting = "# Rooms\n\nMeeting room reservations last 2 hours.";
        evidence("How long may I hold a meeting room?", meeting, Supported);
        evidence("How long may I hold a study room?", meeting, Unresolved);
    }

    #[test]
    fn context_meaning_preserves_an_independent_permission_claim() {
        let body = "# Tablets\n\nTablets cannot be taken home.\n\nTablet loans last 2 hours.";
        let mut kinds = Vec::new();
        crate::extract::claims::visit(body, None, |claim| kinds.push(claim.key.kind));
        assert_eq!(kinds, [ClaimKind::Polarity, ClaimKind::Quantity]);
        evidence("How long can I take a tablet home?", body, Unresolved);
    }

    #[test]
    fn context_meaning_uses_restrictions_and_never_guesses_from_a_modifier() {
        const HOME: &str = "How long can I take a tablet home?";
        const LOCAL: &str = "How long can I use a tablet on site?";
        for restriction in [
            "For use in the library only.",
            "Tablets cannot be taken home.",
            "Devices must stay on site.",
        ] {
            for separator in [" ", "\n\n"] {
                let body =
                    format!("# Tablets\n\nTablet loans last 2 hours.{separator}{restriction}");
                evidence(HOME, &body, Unresolved);
                assert_eq!(
                    evidence(LOCAL, &body, Supported),
                    [Some("Tablet loans last 2 hours.")]
                );
            }
        }
        let body = "# Tablet loans\n\nLoans last 5 days.";
        evidence(HOME, body, Supported);
        for query in [
            LOCAL,
            "How long can I use a tablet?",
            "How long can I take a tablet case home?",
            "How long can I take a staff tablet home?",
            "How long can I check a tablet at home?",
        ] {
            evidence(query, body, Unresolved);
        }
        for label in [
            "No off-site use",
            "Home and on-site rules",
            "Accessories for tablets",
            "Tablet case loans",
        ] {
            evidence(
                HOME,
                &format!("# {label}\n\nLoans last 5 days."),
                Unresolved,
            );
        }
        assert!(assess(
            "How long can I take a \"tablet\" home?",
            body,
            None,
            None,
            true
        )
        .is_none());
    }

    #[test]
    fn sufficiency_attaches_an_exception_to_its_own_rule() {
        let intro = "# Bibliothèque\n\nBooks you renew are due after 7 days. Except for staff.";
        assert_eq!(evidence(BOOKS, intro, Unresolved), [None, None]);
        let rule = "Book renewals are limited to 4 items.";
        let text = format!("{intro}\n\n## Terms\n\n{rule}");
        let reversed = "Who is exempt and how many books can I renew?";
        assert_eq!(evidence(reversed, &text, Partial), [None, Some(rule)]);
        for extra in [
            " Except for volunteers.",
            "\n\nExcept for volunteers.",
            "\n\n### Exemptions\n\n- Except for volunteers.",
        ] {
            assert_eq!(
                evidence(BOOKS, &format!("{text}{extra}"), Supported),
                [Some(rule), Some("Except for volunteers.")]
            );
        }
        for extra in [
            "\n\n### Exceptions\n\nSee below.",
            "\n\n## Parking\n\n### Exceptions\n\nStaff.",
            "\n\n<!-- Collapsed sections: Exceptions -->",
            "\n\nOnly for paid plans.",
        ] {
            assert_eq!(
                evidence(BOOKS, &format!("{text}{extra}"), Partial),
                [Some(rule), None]
            );
        }
    }

    #[test]
    fn sufficiency_requires_a_real_answer_and_respects_literal_and_edition_checks() {
        let rule = "Book renewals are limited to 7 items.";
        for body in [
            format!("# Books\n\n> {rule}"),
            format!("# Books\n\n~~~\n{rule}\n~~~"),
            format!("# {BOOKS}\n\nRead the policy below."),
        ] {
            assert_eq!(evidence(BOOKS, &body, Unresolved), [None, None]);
        }
        let body = format!("# Books v3.1\n\n{rule} See v3.2 for current rules.");
        let result = assess(
            "How many books may be renewed under v3.2?",
            &body,
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(result.status, Unresolved);
        assert!(result.claims.is_empty());
        for query in [
            "book renewals",
            "How many \"books\" can I renew?",
            "Where is the library?",
            "How many books can I renew and who is exempt and when do I pay?",
        ] {
            assert!(assess(query, &body, None, None, true).is_none());
        }
    }

    #[test]
    fn sufficiency_preserves_all_relevant_disputes_and_the_order_of_independent_facts() {
        let rule = "Book renewals are limited to 7 items.";
        let second = "Members cannot export reports.";
        let body = format!("# Terms\n\n{rule}\n\n{second}\n\nBook renewals are limited to 9 items.\n\nFines start after 7 days.");
        let query = "Can members export reports and how many books can I renew?";
        assert_eq!(
            evidence(query, &body, Supported),
            [Some(second), Some(rule)]
        );
        let result = assess(query, &body, None, None, true).unwrap();
        assert_eq!(result.claims.len(), 3);
        assert!(result
            .claims
            .iter()
            .all(|span| result.supports_claim(*span)));
        let partial = "# Terms\n\nMembers cannot export reports.";
        assert_eq!(evidence(query, partial, Partial), [Some(second), None]);
    }

    #[test]
    fn sufficiency_distinguishes_scope_and_rate_from_measurement() {
        let body = "# Terms\n\nBook renewals are limited to 8 items per day.";
        for query in [
            "How many books can I renew per week?",
            "How many art books can I renew?",
            "How long can I renew a book?",
        ] {
            assert_eq!(evidence(query, body, Unresolved), [None]);
        }
        evidence("How many books can I renew each day?", body, Supported);
        let clock = "When do guest passes expire?";
        for subject in ["Visitor badges", "Guest pass receipts"] {
            evidence(
                clock,
                &format!("# Guest passes\n\n{subject} expire after 24 hours."),
                Unresolved,
            );
        }
        evidence(
            clock,
            "# Terms\n\nGuest passes expire after 24 hours.",
            Supported,
        );
    }
}
