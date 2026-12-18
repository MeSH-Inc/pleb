//! Advisory comparisons across distinct sources, never votes on authority.
//! Keep one deterministic witness per page, with both original text spans.
pub use crate::extract::claims::ClaimKind;
use crate::extract::claims::{visit, Key};
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct ClaimConflict {
    pub peer_index: usize,
    pub kind: ClaimKind,
    /// Half-open UTF-8 byte ranges in the two returned content strings.
    pub span: [usize; 2],
    pub peer_span: [usize; 2],
}

impl ClaimConflict {
    pub fn cue(self) -> String {
        let peer = self.peer_index + 1;
        let [start, end] = self.span;
        let [other, last] = self.peer_span;
        format!("Possible claim conflict with source #{peer}. Compare bytes {start}..{end} here with {other}..{last} there and check both exceptions before citing.")
    }
}

#[derive(Clone, Copy)]
struct Witness {
    index: usize,
    span: [usize; 2],
    value: u64,
    relevant: bool,
}

/// Group identical assertions by final URL. A source that supplies competing
/// values for one key cannot unambiguously witness either side of a dispute.
pub(crate) fn compare<'a>(
    query: Option<&str>,
    pages: impl Iterator<
        Item = (
            usize,
            &'a str,
            &'a str,
            Option<&'a str>,
            Option<&'a crate::extract::FocusSupport>,
        ),
    >,
) -> HashMap<usize, ClaimConflict> {
    let mut groups = HashMap::<Key, HashMap<usize, Vec<Witness>>>::new();
    let mut sources = HashMap::new();
    for (index, url, content, title, support) in pages {
        let Ok(url) = url::Url::parse(url) else {
            continue;
        };
        let source = *sources
            .entry(crate::extract::url::normalize_crawl_url(&url))
            .or_insert(index);
        visit(content, title, |fact| {
            let group = groups.entry(fact.key).or_default();
            group.entry(source).or_default().push(Witness {
                index,
                span: fact.span,
                value: fact.value,
                relevant: support.is_none_or(|s| s.supports_claim(fact.span)),
            });
        });
    }
    let query = query.unwrap_or_default();
    let terms = crate::extract::focus::scoring_terms(query);
    let rank_claim = crate::extract::claims::ranker(query, &terms);
    let mut pairs = HashMap::new();
    for (key, group) in groups {
        if group.len() < 2 {
            continue;
        }
        let eligible = group
            .values()
            .filter(|rows| rows.iter().all(|r| r.value == rows[0].value))
            .flatten()
            // Never filter before testing same-source ambiguity above.
            .filter(|w| w.relevant);
        // Input order, not worker completion order or hash iteration, breaks ties.
        let order = |w: &&Witness| (w.index, w.span);
        let Some(first) = eligible.clone().min_by_key(order) else {
            continue;
        };
        let Some(other) = eligible
            .clone()
            .filter(|w| w.value != first.value)
            .min_by_key(order)
        else {
            continue;
        };
        let relevance = Reverse(rank_claim(&key));
        for w in eligible {
            let peer = if w.value == first.value { other } else { first };
            let flag = ClaimConflict {
                peer_index: peer.index,
                kind: key.kind,
                span: w.span,
                peer_span: peer.span,
            };
            // Break ties by the same ordered pair on both sides. Picking
            // each page's first span independently can point at two issues.
            let left = (w.index, w.span);
            let right = (peer.index, peer.span);
            let rank = (relevance, left.min(right), left.max(right));
            let best = pairs.entry((w.index, peer.index)).or_insert((rank, flag));
            if rank < best.0 {
                *best = (rank, flag);
            }
        }
    }
    // A page can disagree with several different peers. For equally
    // relevant pairs preserve its earliest disputed statement.
    let mut flags = HashMap::new();
    for ((index, peer), ((relevance, _, _), flag)) in pairs {
        let rank = (relevance, flag.span, peer, flag.peer_span);
        let best = flags.entry(index).or_insert((rank, flag));
        if rank < best.0 {
            *best = (rank, flag);
        }
    }
    flags
        .into_iter()
        .map(|(index, (_, flag))| (index, flag))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scoped<'a>(
        query: Option<&str>,
        pages: impl Iterator<Item = (usize, &'a str, &'a str, Option<&'a str>)>,
    ) -> HashMap<usize, ClaimConflict> {
        super::compare(
            query,
            pages.map(|(i, url, body, title)| (i, url, body, title, None)),
        )
    }

    fn compare<'a>(
        pages: impl Iterator<Item = (usize, &'a str, &'a str, Option<&'a str>)>,
    ) -> HashMap<usize, ClaimConflict> {
        scoped(None, pages)
    }

    #[test]
    fn scoped_claims_rank_a_shared_dispute_even_with_opposite_paragraph_order() {
        let a = "# Access\n\nReserved lockers expire after 72 days.\n\nReserved rooms expire after 14 days.";
        let b = "# Access\n\nReserved rooms expire after 28 days.\n\nReserved lockers expire after 96 days.";
        let pages = [
            (0, "https://a.example/x", a, None),
            (1, "https://b.example/x", b, None),
        ];
        for (query, expected) in [
            ("When do reserved rooms expire?", "rooms"),
            ("lockers", "lockers"),
            ("When does a room expire?", "rooms"),
            ("reserved", "lockers"),
        ] {
            for rows in [pages, [pages[1], pages[0]]] {
                let flags = scoped(Some(query), rows.into_iter());
                for (i, page) in [a, b].into_iter().enumerate() {
                    let [start, end] = flags[&i].span;
                    assert!(page[start..end].contains(expected), "{query}: {flags:?}");
                    assert_eq!(flags[&i].span, flags[&(1 - i)].peer_span);
                }
            }
        }
    }

    #[test]
    fn scoped_claims_use_heading_context_to_break_statement_ties() {
        let a = "# Policies\n\n## Rome\n\nRooms expire after 72 days.\n\n## Paris\n\nRooms expire after 7 days.";
        let b = "# Policies\n\n## Rome\n\nRooms expire after 96 days.\n\n## Paris\n\nRooms expire after 12 days.";
        let query = "When do rooms expire in Paris?";
        let pages = [
            (0, "https://a.example/x", a, None),
            (1, "https://b.example/x", b, None),
        ];
        let flags = scoped(Some(query), pages.into_iter());
        assert_eq!(flags[&0].span[0], a.rfind("Rooms").unwrap());
        assert_eq!(flags[&1].span[0], b.rfind("Rooms").unwrap());
    }

    #[test]
    fn scoped_claims_rank_the_primary_question_ahead_of_scattered_words() {
        let a = "# Access\n\nExempt users receive guest passes within 72 hours.\n\nGuest passes expire after 7 days.";
        let b = "# Access\n\nExempt users receive guest passes within 96 hours.\n\nGuest passes expire after 12 days.";
        let pages = [
            (0, "https://a.example/x", a, None),
            (1, "https://b.example/x", b, None),
        ];
        let query = "When do guest passes expire and which users are exempt?";
        let flags = scoped(Some(query), pages.into_iter());
        assert_eq!(flags[&0].span[0], a.find("Guest").unwrap());
        assert_eq!(flags[&1].span[0], b.find("Guest").unwrap());
    }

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

    #[test]
    fn spans_point_to_the_earliest_disputed_statement_with_its_own_peer() {
        let a = (1, "https://a.example/p", "# Guide\n\n## Reports\n\nRésumé. Guests can export data. Reports expire after 90 days.", None);
        let b = (
            0,
            "https://b.example/p",
            "# Guide\n\n## Reports\n\nReports expire in 30 days.",
            None,
        );
        let c = (
            4,
            "https://c.example/p",
            "# Guide\n\n## Reports\n\nNote. Guests are not permitted to export data.",
            None,
        );
        for rows in [[a, b, c], [b, c, a], [c, a, b]] {
            let flags = compare(rows.into_iter());
            let read = |text: &'static str, [i, j]: [usize; 2]| &text[i..j];
            assert_eq!(flags[&1].peer_index, 4);
            assert_eq!(read(a.2, flags[&1].span), "Guests can export data.");
            assert_eq!(
                read(c.2, flags[&1].peer_span),
                "Guests are not permitted to export data."
            );
            assert_eq!(
                read(a.2, flags[&0].peer_span),
                "Reports expire after 90 days."
            );
            assert_eq!(flags[&0].kind, ClaimKind::Quantity);
        }
    }

    #[test]
    fn prose_boundaries_and_explicit_scope_prevent_spurious_comparisons() {
        let a = (
            0,
            "https://a.example/p",
            "# Guide\n\nMembers can export data.",
            None,
        );
        for passage in [
            "> Members cannot export data.",
            "    Members cannot export data.",
            "```\nMembers cannot export data.\n```",
            "~~Members cannot export data.~~",
            "Members cannot export data?",
            "For trial accounts only:\n\nMembers cannot export data.",
            "Members cannot export data.\n\nUnless a manager approves.",
            "Members cannot export data unless a manager approves.",
            "Members cannot export data if the plan is locked.",
            "### Archived\n\nMembers cannot export data.",
            "Members may export data.\n\nMembers cannot export data.",
            "Members are not required to export data.",
        ] {
            let text = format!("# Guide\n\n{passage}");
            let b = (1, "https://b.example/p", text.as_str(), None);
            assert!(compare([a, b].into_iter()).is_empty(), "{passage}");
        }
        let alias = (
            2,
            "https://a.example/p#alt",
            "# Guide\n\nMembers cannot export data.",
            None,
        );
        let other = (1, "https://b.example/p", alias.2, None);
        assert!(compare([alias, other, a].into_iter()).is_empty());
    }

    #[test]
    fn scoped_claims_match_explicit_exceptions_only_on_their_owner() {
        let header = "# Rooms\n\n## Expiry\n\nRésumé. ";
        let a = "Bookings expire after 14 days.";
        let b = "Bookings expire after 28 days.";
        let check = |left: &str, right: &str, conflict| {
            let first = format!("{header}{a}{left}");
            let second = format!("{header}{b}{right}");
            let flags = compare(
                [
                    (0, "https://a.example/x", first.as_str(), None),
                    (1, "https://b.example/x", second.as_str(), None),
                ]
                .into_iter(),
            );
            assert_eq!(
                flags.len(),
                if conflict { 2 } else { 0 },
                "{first} vs {second}"
            );
            if conflict {
                for (i, rule) in [a, b].iter().enumerate() {
                    assert_eq!(flags[&i].peer_index, 1 - i);
                    assert_eq!(flags[&i].span, [header.len(), header.len() + rule.len()]);
                    assert_eq!(flags[&i].span, flags[&(1 - i)].peer_span);
                }
            }
        };
        check(" Excludes transfers.", " Excludes gift cards.", true);
        check(
            " Excludes all weekday bookings.",
            " Excludes all weekend bookings.",
            false,
        );
        check(
            " Excludes all weekday bookings.",
            "\n\nExcludes all weekday bookings.",
            true,
        );
        let adjacent = "\n\nExcept for all weekday bookings.";
        let inline = " Except for all weekday bookings.";
        let headed = "\n\n### Exceptions\n\nExcept for **all** weekday bookings.";
        for layout in [adjacent, inline, headed] {
            check(layout, headed, true);
            check(layout, inline, true);
            check(layout, " Except for all weekend bookings.", false);
            check(
                layout,
                "\n\n### Exceptions for staff\n\nExcept for all weekday bookings.",
                false,
            );
            check(
                layout,
                "\n\n### Exceptions\n\n#### Staff\n\nExcept for all weekday bookings.",
                false,
            );
            check(
                layout,
                "\n\nOther terms apply.\n\nExcept for all weekday bookings.",
                false,
            );
            check(
                layout,
                "\n\n## Exceptions\n\nExcept for all weekday bookings.",
                false,
            );
        }
        check(
            "\n\nOnly for weekday bookings.",
            "\n\n### Exceptions\n\nOnly for weekday bookings.",
            false,
        );
        let staff = "\n\n### Exceptions for staff\n\nWeekend bookings.";
        let guests = "\n\n### Exceptions for guests\n\nWeekday bookings.";
        let ordered = format!("{staff}{guests}");
        check(&ordered, &format!("{guests}{staff}"), true);
        check(
            &ordered,
            &format!("{guests}{staff}")
                .replace("guests", "STAFF")
                .replace("staff", "guests"),
            false,
        );
        check(&ordered, &format!("{staff}{staff}{guests}"), false);
    }

    #[test]
    fn scoped_claims_preserve_visible_parent_conditions_across_format_changes() {
        for heading in ["## Exceptions", "### Exceptions"] {
            let page = |days, suffix| {
                format!("# Rooms\n\n## Expiry\n\nReservations expire after {days} days.\n\n{heading}{suffix}")
            };
            let a = page(14, "\n\nExcept for all weekday bookings.");
            for (suffix, expected) in [
                (":\n\nExcept for all weekday bookings.", 2),
                ("\n\nExcept for **all** weekday bookings.", 2),
                ("\n\n- Except for all weekday bookings.", 2),
                ("\n\nExcept for all weekend bookings.", 0),
                (" for trainees\n\nExcept for all weekday bookings.", 0),
            ] {
                let b = page(28, suffix);
                let flags = compare(
                    [
                        (0, "https://a.example/p", a.as_str(), None),
                        (1, "https://b.example/p", b.as_str(), None),
                    ]
                    .into_iter(),
                );
                assert_eq!(flags.len(), expected, "{a} vs {b}");
            }
        }
    }

    #[test]
    fn scoped_claims_use_only_exceptions_under_the_same_rule() {
        for (child, related) in [
            ("### Exceptions", true),
            ("### Exceptions:\n\n- ", true),
            (
                "### History\n\nRevised.\n\n### Exemption\n\n#### Guests",
                true,
            ),
            ("## Parking\n\n### Exceptions", false),
        ] {
            for same in [true, false] {
                let page = |days, group| {
                    let separator = if child.ends_with("- ") { "" } else { "\n\n" };
                    format!("# Rooms\n\n## Expiry\n\nReservations expire after {days} days.\n\n{child}{separator}Except for {group} bookings.")
                };
                let a = page(14, "weekday");
                let b = page(28, if same { "weekday" } else { "weekend" });
                let flags = compare(
                    [
                        (0, "https://a.example/p", a.as_str(), None),
                        (1, "https://b.example/p", b.as_str(), None),
                    ]
                    .into_iter(),
                );
                assert_eq!(
                    flags.len(),
                    if same || !related { 2 } else { 0 },
                    "{a} vs {b}"
                );
                if let Some(flag) = flags.get(&0) {
                    let [lo, hi] = flag.span;
                    assert_eq!(&a[lo..hi], "Reservations expire after 14 days.");
                    assert_eq!(flag.span, flags[&1].peer_span);
                }
            }
        }
    }

    #[test]
    fn scoped_claims_preserve_qualifiers_and_original_bytes() {
        for (a, b, conflict) in [
            (
                "For morning sessions only.\n\nMembers may book.",
                "For night sessions only.\n\nMembers cannot book.",
                false,
            ),
            (
                "Edition v1.0\n\nMembers may book.",
                "Edition v2.0\n\nMembers cannot book.",
                false,
            ),
            (
                "Reservations expire after 36 hours. Only for paid bookings.",
                "Reservations expire after 12 hours. Only for free bookings.",
                false,
            ),
            (
                "Reservations expire after 36 hours. Only for paid bookings.",
                "Reservations expire after 12 hours. Only for paid bookings.",
                true,
            ),
            (
                "Tier 2 members may book.",
                "Tier 3 members cannot book.",
                false,
            ),
            (
                "Tier 2 members may book.",
                "Tier 2 members cannot book.",
                true,
            ),
            ("Members may book.", "Members can’t book.", true),
            ("Members may book.", "Members **cannot** book.", true),
            ("Members may book.", "Members ~~cannot~~ book.", false),
        ] {
            let first = format!("# Studio booking\n\n{a}");
            let second = format!("# Studio booking\n\n{b}");
            let flags = compare(
                [
                    (0, "https://a.example/p", first.as_str(), None),
                    (1, "https://b.example/p", second.as_str(), None),
                ]
                .into_iter(),
            );
            assert_eq!(flags.len(), if conflict { 2 } else { 0 }, "{a} vs {b}");
            if conflict {
                assert_eq!(flags[&0].span, flags[&1].peer_span);
                let [start, end] = flags[&1].span;
                assert_eq!(
                    &second[start..end],
                    b.split_once(". ")
                        .map_or(b, |(part, _)| &b[..part.len() + 1])
                );
            }
        }
    }

    #[test]
    fn permission_synonyms_and_thresholds_keep_units_and_operators() {
        for (a, b, kind) in [
            (
                "Pets are permitted.",
                "Pets are forbidden.",
                ClaimKind::Polarity,
            ),
            (
                "The offer expires after 1 day.",
                "The offer expires in 3 days.",
                ClaimKind::Quantity,
            ),
            (
                "A receipt is required for orders over $30.",
                "A receipt is required for orders over $75.",
                ClaimKind::Condition,
            ),
        ] {
            let first = format!("# Terms\n\n{a}");
            let second = format!("# Terms\n\n{b}");
            let flags = compare(
                [
                    (0, "https://a.example/p", first.as_str(), None),
                    (1, "https://b.example/p", second.as_str(), None),
                ]
                .into_iter(),
            );
            assert_eq!(flags[&0].kind, kind);
            assert_eq!(flags[&1].kind, kind);
        }
    }
}
