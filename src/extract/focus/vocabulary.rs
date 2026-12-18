//! Relate an English action to the subject of a measured rule. This is
//! retrieval evidence only. Never rewrite text or merge two assertion keys.
mod context;
pub(in crate::extract) use context::location_restriction;

use super::{interrogative, light_stem, question_clauses, scoring_terms, SectionBlock};
use crate::extract::claims;

// Only normalize recognized actions in measured questions. Keeping their
// forms together lets us distinguish the action from a noun object such
// as "loan" in "how long can a loan be extended?".
const ACTIONS: &[(&str, &[&str])] = &[
    ("renewal", &["renew", "renewed", "renewing"]),
    (
        "rental",
        &["rent", "rented", "renting", "hire", "hired", "hiring"],
    ),
    ("reservation", &["reserve", "reserved", "reserving"]),
    ("extension", &["extend", "extended", "extending"]),
    ("submission", &["submit", "submitted", "submitting"]),
    ("withdrawal", &["withdraw", "withdrawn", "withdrawing"]),
    ("approval", &["approve", "approved", "approving"]),
    ("removal", &["remove", "removed", "removing"]),
    ("application", &["apply", "applied", "applying"]),
    (
        "cancellation",
        &["cancel", "canceled", "cancelled", "canceling", "cancelling"],
    ),
    ("delivery", &["deliver", "delivered", "delivering"]),
    ("registration", &["register", "registered", "registering"]),
    ("reimbursement", &["reimburse", "reimbursed", "reimbursing"]),
    ("shipment", &["ship", "shipped", "shipping"]),
    ("storage", &["store", "stored", "storing"]),
    ("payment", &["pay", "paid", "paying"]),
    ("publication", &["publish", "published", "publishing"]),
    ("deletion", &["delete", "deleted", "deleting"]),
    (
        "loan",
        &["borrow", "borrowed", "borrowing", "keep", "kept", "keeping"],
    ),
    ("outgoing", &["send", "sent", "sending"]),
];

fn action<'a>(terms: &'a [String], clause: &str) -> Option<(&'a String, &'static str)> {
    // Particles are stopwords during ordinary ranking. Check adjacency
    // before they are dropped. "Hand out" must never mean "hand in".
    let phrasal = clause
        .split_whitespace()
        .zip(clause.split_whitespace().skip(1))
        .find_map(|(verb, next)| {
            let noun = match (verb, next.trim_end_matches(['?', '？', '.'])) {
                ("check" | "checked" | "checking", "out") => "loan",
                ("hand" | "handed" | "handing" | "turn" | "turned" | "turning", "in") => {
                    "submission"
                }
                _ => return None,
            };
            Some((verb, noun))
        });
    let mut verbs = terms.iter().filter_map(|word| {
        if let Some((_, noun)) = phrasal.filter(|(verb, _)| word == verb) {
            return Some((word, noun));
        }
        ACTIONS
            .iter()
            .find(|(_, forms)| forms.contains(&word.as_str()))
            .map(|(event, _)| (word, *event))
    });
    if let Some(first) = verbs.next() {
        return verbs.next().is_none().then_some(first);
    }
    let mut nouns = terms.iter().filter_map(|word| {
        let stem = singular(word);
        ACTIONS
            .iter()
            .find(|(event, _)| *event == stem)
            .map(|(event, _)| (word, *event))
    });
    let first = nouns.next()?;
    nouns.next().is_none().then_some(first)
}

// Nouns may differ in number. Applying the verb stemmer to them
// would also conflate a "booking" with a "book".
fn singular(word: &str) -> std::borrow::Cow<'_, str> {
    if word.ends_with('s') {
        light_stem(word).into_cow()
    } else {
        word.into()
    }
}

fn mail_word(word: &str) -> bool {
    matches!(word.trim_end_matches('s'), "email" | "message" | "mail")
}

pub(in crate::extract) fn duration(word: &str) -> bool {
    matches!(
        word.trim_end_matches('s'),
        "second" | "minute" | "hour" | "day" | "week" | "month" | "year"
    )
}

#[derive(PartialEq)]
enum Measure {
    Duration,
    Count,
    Unit(String),
}

impl Measure {
    // The numerator determines the answer type. "How many books per
    // week" asks for a count even though a time unit appears later.
    fn requested(clause: &str) -> Option<Self> {
        if clause.starts_with("how long ")
            || clause.starts_with("how soon ")
            || clause.starts_with("how quickly ")
        {
            return Some(Self::Duration);
        }
        if clause.starts_with("what is the limit ")
            || clause.starts_with("what is the maximum number ")
        {
            return Some(Self::Count);
        }
        let unit = clause
            .strip_prefix("how many ")?
            .split_whitespace()
            .next()?;
        Some(match unit {
            "percent" | "kb" | "mb" | "gb" | "byte" | "bytes" | "file" | "files" | "request"
            | "requests" => Self::Unit(unit.trim_end_matches('s').to_owned()),
            _ if duration(unit) => Self::Duration,
            _ => Self::Count,
        })
    }

    fn matches(&self, unit: &str) -> bool {
        match self {
            Self::Duration => duration(unit),
            Self::Count => unit == "item",
            Self::Unit(expected) => unit == expected,
        }
    }
}

pub(in crate::extract) struct Request {
    verb: String,
    noun: &'static str,
    topics: Vec<String>,
    measure: Measure,
    meaning: Option<context::Meaning>,
}

impl Request {
    pub(in crate::extract) fn new(query: &str) -> Option<Self> {
        if query.contains('"') || !interrogative(query) {
            return None;
        }
        let (first, second) = question_clauses(query).unwrap_or((query, ""));
        let mut candidates = [first, second].into_iter().filter_map(|clause| {
            let lower = clause.trim_start().to_ascii_lowercase();
            let measure = Measure::requested(&lower);
            if measure == Some(Measure::Duration)
                || lower.starts_with("when ")
                || lower.starts_with("how much time ")
            {
                if let Some(request) = context::Meaning::request(&lower) {
                    return Some(request);
                }
            }
            let measure = measure?;
            let terms = scoring_terms(clause);
            let (verb, noun) = action(&terms, &lower)?;
            let topics: Vec<_> = terms
                .iter()
                .filter(|term| {
                    *term != verb
                        && !matches!(
                            term.as_str(),
                            "many"
                                | "long"
                                | "soon"
                                | "quickly"
                                | "each"
                                | "per"
                                | "every"
                                | "allowed"
                                | "permitted"
                                | "limit"
                                | "maximum"
                                | "number"
                        )
                        && !duration(term)
                })
                .cloned()
                .collect();
            // "Keep" alone does not imply a loan, and sending files need
            // not mean mail. Require an appropriate object or measure.
            if matches!(
                verb.as_str(),
                "keep" | "keeping" | "kept" | "hire" | "hired" | "hiring"
            ) && measure != Measure::Duration
            {
                return None;
            }
            if noun == "outgoing" && !topics.iter().any(|s| mail_word(s)) {
                return None;
            }
            (!topics.is_empty()).then(|| Self {
                verb: verb.clone(),
                noun,
                topics,
                measure,
                meaning: None,
            })
        });
        let only = candidates.next()?;
        candidates.next().is_none().then_some(only)
    }

    pub(in crate::extract) fn contextual(&self) -> bool {
        self.meaning.is_some()
    }

    pub(in crate::extract) fn matches_rule<'a>(
        &self,
        subject: &'a str,
        predicate: &'a str,
        scope: &'a str,
        headings: impl Iterator<Item = &'a str>,
        sibling_prompt: bool,
    ) -> bool {
        if let Some(meaning) = self.meaning {
            let [object] = self.topics.as_slice() else {
                return false;
            };
            return !sibling_prompt && meaning.matches(object, subject, predicate, scope, headings);
        }
        self.matches(subject, predicate, headings, sibling_prompt)
    }

    fn topic(&self, word: &str) -> bool {
        let stem = singular(word);
        self.topics.iter().any(|term| singular(term) == stem)
    }

    // A loose keyword hit in background prose must not establish the
    // subject of an otherwise unrelated rule before semantic ranking.
    pub(super) fn subject_filter(
        &self,
        index: &super::QueryTermIndex<'_>,
    ) -> impl Fn(usize, &str) -> bool + '_ {
        let mut nouns = vec![None; index.weights.len()];
        for topic in &self.topics {
            if let Some(id) = index.lookup(topic) {
                nouns[id] = Some(singular(topic));
            }
        }
        move |id, word| {
            nouns[id]
                .as_ref()
                .is_none_or(|noun| *noun == singular(word))
        }
    }

    fn noun(&self, word: &str) -> bool {
        singular(word) == self.noun
    }

    pub(in crate::extract) fn matches<'a>(
        &self,
        subject: &str,
        predicate: &str,
        headings: impl Iterator<Item = &'a str>,
        sibling_prompt: bool,
    ) -> bool {
        let unit = predicate.split_whitespace().next().unwrap_or_default();
        if !self.measure.matches(unit) {
            return false;
        }

        // Only the head of a measured noun phrase names the rule. A
        // "rental receipt" measures a receipt, and "book clubs" are not books.
        let Some(phrase) = [
            " limited to",
            " expire in",
            " expires in",
            " last",
            " lasts",
            " take",
            " takes",
            " within",
        ]
        .iter()
        .find_map(|end| subject.strip_suffix(end)) else {
            return false;
        };
        let phrase = phrase.strip_prefix("the ").unwrap_or(phrase);
        if self.noun == "outgoing" {
            return phrase.strip_prefix("outgoing ").is_some_and(mail_word);
        }
        // A byte unit can qualify a file submission without a redundant
        // "file" in the question. Do not accept arbitrary file categories.
        if let [unit] = &self.topics[..] {
            if self.noun == "submission"
                && matches!(unit.as_str(), "byte" | "bytes" | "kb" | "mb" | "gb")
                && matches!(phrase, "file submissions" | "file submission")
            {
                return true;
            }
        }
        let object_matches = |object: &str| {
            object.split_whitespace().all(|word| self.topic(word))
                && (self.measure != Measure::Count
                    || self
                        .topics
                        .iter()
                        .take_while(|term| term.as_str() != "under")
                        .all(|term| {
                            object
                                .split_whitespace()
                                .any(|w| singular(w) == singular(term))
                        }))
        };
        if let Some((event, object)) = phrase
            .split_once(" of ")
            .or_else(|| phrase.split_once(" for "))
        {
            return self.noun(event) && object_matches(object);
        }
        if let Some((object, event)) = phrase.rsplit_once(' ') {
            return self.noun(event) && object_matches(object);
        }
        // Hiring can also refer to a person. Require the source to
        // explicitly name the rented object before applying this alias.
        if matches!(self.verb.as_str(), "hire" | "hired" | "hiring") || !self.noun(phrase) {
            return false;
        }
        if self.topics.len() == 1 && self.topic(unit) {
            return true;
        }
        // Only the nearest specific heading can supply scope. Skip
        // structural labels, and distinguish "Book clubs" from "Books".
        for (depth, name) in headings.enumerate() {
            let head = name
                .split_whitespace()
                .rev()
                .map(|w| w.trim_end_matches(':'))
                .find(|w| {
                    !self.noun(w)
                        && !super::numbered_version(w)
                        && !matches!(
                            *w,
                            "terms"
                                | "rules"
                                | "other"
                                | "policies"
                                | "policy"
                                | "limits"
                                | "conditions"
                                | "details"
                                | "and"
                                | "faq"
                                | "help"
                                | "questions"
                                | "answers"
                                | "common"
                        )
                });
            if let Some(head) = head {
                // A nearby question can supply an object under a general
                // guide. It cannot override an explicit article subject.
                return self.topic(head)
                    || (depth > 0
                        && sibling_prompt
                        && matches!(
                            head,
                            "library"
                                | "access"
                                | "guide"
                                | "handbook"
                                | "information"
                                | "services"
                        ));
            }
        }
        sibling_prompt
    }

    // Only a single question about this action may supply a missing
    // subject. Never combine an action in one FAQ with an object in another.
    fn prompt(&self, sections: &[SectionBlock<'_>]) -> bool {
        let mut found = false;
        for section in sections.iter().rev().take_while(|s| s.level > 1) {
            if section.level != 2 || !super::question_only(&section.heading, &section.body, None) {
                continue;
            }
            let label = super::normalize_heading_label(&section.heading);
            let body = super::markdown_visible_text_cow(&section.body);
            for question in [label.as_str(), body.as_ref()] {
                for q in question
                    .split_inclusive(['?', '？'])
                    .filter(|s| s.ends_with(['?', '？']))
                {
                    let q = q.trim().trim_start_matches(['-', '*', '+']).trim();
                    let q = q
                        .split_once(':')
                        .filter(|(prefix, _)| {
                            prefix.eq_ignore_ascii_case("q")
                                || prefix.eq_ignore_ascii_case("question")
                        })
                        .map_or(q, |(_, tail)| tail.trim());
                    let Some(other) = Self::new(q) else {
                        continue;
                    };
                    if other.noun != self.noun {
                        continue;
                    }
                    if found
                        || other.meaning != self.meaning
                        || other.measure != self.measure
                        || other.topics.len() != self.topics.len()
                        || !other.topics.iter().all(|word| self.topic(word))
                    {
                        return false;
                    }
                    found = true;
                }
            }
        }
        found
    }

    // Use the same parsed statements for selection and conflict priority.
    // Map byte offsets back to the original sections, even for identical
    // paragraphs in different branches of the document.
    pub(super) fn promote<'a>(
        &self,
        content: &'a str,
        sections: &mut [SectionBlock<'a>],
        scores: &mut [f64],
    ) -> bool {
        let prefix = self.noun.trim_end_matches('y');
        if !self.contextual()
            && !content.split(|c: char| !c.is_ascii_alphabetic()).any(|w| {
                w.get(..prefix.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
            })
        {
            return false;
        }
        let mut matched = false;
        let mut implicit = None;
        let mut competing = false;
        let bonus = scores.iter().copied().fold(0., f64::max) + 1.;
        claims::visit(content, None, |fact| {
            let [start, end] = fact.span;
            let pos = sections.partition_point(|section| section.start <= start);
            let Some(i) = pos.checked_sub(1) else { return };
            if sections[i].measured.is_some() {
                return;
            }
            if fact.key.answers(self, false) {
                scores[i] = scores[i].max(bonus);
                sections[i].measured = Some(&content[start..end]);
                matched = true;
            } else if sections[i].level == 2 && fact.key.answers(self, true) {
                // Defer until we have seen every candidate. First occurrence
                // and proximity cannot resolve two plausible subjects.
                competing |= implicit.replace((i, &content[start..end])).is_some();
            }
        });
        if let Some((i, text)) =
            implicit.filter(|(i, _)| !matched && !competing && self.prompt(&sections[..*i]))
        {
            scores[i] = scores[i].max(bonus);
            sections[i].measured = Some(text);
            matched = true;
        }
        matched
    }

    // The selected excerpt can omit the FAQ supplying a bare rule's object.
    // Reuse the original unique-prompt check, never infer it from the query.
    pub(in crate::extract) fn implicit_rule<'a>(&self, content: &'a str) -> Option<&'a str> {
        let (_, mut sections) = super::split_sections(content);
        let mut scores = vec![0.; sections.len()];
        self.promote(content, &mut sections, &mut scores);
        sections.into_iter().find_map(|s| s.measured)
    }

    // A direct verb can specify the clock without a nominalized subject.
    // Require the whole object, including any actor, so bicycle owners who
    // rent a locker cannot establish the rental period of a bicycle.
    pub(in crate::extract) fn direct_duration(&self, subject: &str, unit: &str) -> bool {
        if self.contextual() || self.measure != Measure::Duration || !duration(unit) {
            return false;
        }
        let Some(clause) = subject
            .strip_suffix(" for")
            .or_else(|| subject.strip_suffix(" are due after"))
            .or_else(|| subject.strip_suffix(" is due after"))
        else {
            return false;
        };
        let terms = scoring_terms(clause);
        let Some((verb, noun)) = action(&terms, clause) else {
            return false;
        };
        noun == self.noun
            && self.topics.len() + 1 == terms.len()
            && terms
                .iter()
                .filter(|w| *w != verb)
                .all(|word| self.topic(word))
    }

    pub(super) fn terms(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.verb.as_str()).chain(self.topics.iter().map(String::as_str))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::focus::focused_projection;

    const QUERY: &str = "How many books can I renew and who is exempt?";
    const RULE: &str = "Renewals are limited to 7 items.";
    const SCOPE: &str = "Except for library volunteers.";

    #[test]
    fn semantic_vocabulary_normalizes_actions_without_expanding_literal_requests() {
        for query in [
            "How many books can be renewed?",
            "What is the limit for renewing books?",
            "How many book renewals are allowed?",
            "Who is exempt and how many books can be renewed?",
        ] {
            let request = Request::new(query).unwrap();
            let applies = |subject| request.matches(subject, "item", std::iter::empty(), false);
            assert!(applies("book renewals limited to"), "{query}");
            assert!(!applies("booking renewals limited to"));
            assert!(!applies("membership renewals limited to"));
        }
        assert!(Request::new("How many books can be renewed or reserved?").is_none());
        assert!(Request::new(r#"How many books can be "renewed"?"#).is_none());
        assert!(Request::new("How many files can I send?").is_none());
        assert!(Request::new("How long can I check the book?").is_none());
        for verb in ["keep", "borrow", "check out"] {
            let request = Request::new(&format!("How long can I {verb} a book?")).unwrap();
            let applies = |subject| request.matches(subject, "day", std::iter::empty(), false);
            assert!(applies("book loans last"));
            assert!(!applies("book loan records expire in"));
            assert!(!applies("equipment loans last"));
        }
        let email = Request::new("How many emails can be sent per hour?").unwrap();
        let applies = |subject| email.matches(subject, "item per hour", std::iter::empty(), false);
        assert!(applies("outgoing mail limited to"));
        assert!(!applies("incoming mail limited to"));
        assert!(!applies("outgoing mail receipts limited to"));
    }

    #[test]
    fn semantic_vocabulary_keeps_direction_and_explicit_rental_objects() {
        for verb in ["hand in", "turn in"] {
            let request = Request::new(&format!("How many files can I {verb}?")).unwrap();
            assert!(request.matches("submissions limited to", "file", std::iter::empty(), false));
            assert!(!request.matches(
                "submissions limited to",
                "request",
                std::iter::empty(),
                false
            ));
        }
        assert!(Request::new("How many files can I hand out?").is_none());
        assert!(Request::new("How many files can I turn off?").is_none());
        let request = Request::new("How long can a van be hired?").unwrap();
        let applies = |subject| request.matches(subject, "day", ["guide"].into_iter(), true);
        assert!(applies("van rentals last"));
        assert!(!applies("rentals last"));
        assert!(!applies("van driver rentals last"));
    }

    #[test]
    fn semantic_vocabulary_binds_one_missing_subject_to_one_compatible_question() {
        let question = "How many books may I renew and who is exempt?";
        let ask = "How many books can be renewed and who is exempt?";
        let faq = format!("## Questions\n\n{question}");
        let other = "## Membership\n\nMembership renewals are limited to 72 months.";
        let terms = format!("## Terms\n\nA booking was withdrawn.\n\n{RULE}\n\n{SCOPE}");
        let contains_rule = |body: &str| {
            let doc = format!("# Library access\n\n{body}\n\n{terms}");
            focused_projection(&doc, ask, 800, true).is_some_and(|(out, _)| out.contains(RULE))
        };
        assert!(contains_rule(&format!("{faq}\n\n{other}")));
        assert!(!contains_rule(&faq.replace("books", "cards")));
        assert!(!contains_rule(&format!("{faq}\n\n# New article")));
        assert!(!contains_rule(&format!("{faq}\n\n## Details\n\n{RULE}")));
        assert!(!contains_rule(&format!(
            "{faq}\n\n{}",
            faq.replace("books", "cards")
        )));
    }

    #[test]
    fn semantic_vocabulary_respects_subject_and_measurement() {
        let request = Request::new(QUERY).unwrap();
        let check =
            |subject, unit| request.matches(subject, unit, ["terms", "books"].into_iter(), false);
        assert!(check("book renewals limited to", "item"));
        assert!(check("renewals of books limited to", "item"));
        for subject in [
            "membership renewals limited to",
            "book renewal reminders expire in",
            "renewals for book clubs limited to",
            "renewal requests limited to",
            "book cancellations limited to",
        ] {
            assert!(!check(subject, "item"), "{subject}");
        }
        for unit in ["day", "gb", "percent", "byte"] {
            assert!(!check("book renewals limited to", unit), "{unit}");
        }
        for heading in ["book clubs", "book renewal notices", "memberships"] {
            assert!(!request.matches(
                "renewals limited to",
                "item",
                [heading, "books"].into_iter(),
                true
            ));
        }
        assert!(!request.matches(
            "renewals limited to",
            "item",
            ["terms", "magazine subscriptions"].into_iter(),
            true
        ));
        let files = Request::new("How many files can I submit?").unwrap();
        assert!(!files.matches(
            "submissions limited to",
            "request",
            ["terms", "files"].into_iter(),
            true
        ));
        assert!(files.matches(
            "submissions limited to",
            "file",
            ["terms"].into_iter(),
            false
        ));
        let weekly = Request::new("How many books can I renew per week?").unwrap();
        assert!(weekly.matches(
            "book renewals limited to",
            "item per week",
            std::iter::empty(),
            false
        ));
        assert!(!weekly.matches("book renewals limited to", "day", std::iter::empty(), false));
        let appeal = Request::new("How many files can I submit for an appeal?").unwrap();
        assert!(!appeal.matches(
            "submissions limited to",
            "file",
            ["applications"].into_iter(),
            true
        ));
        assert!(appeal.matches(
            "submissions limited to",
            "file",
            ["appeals"].into_iter(),
            true
        ));
        let sizes = Request::new("How many MB can I submit per file?").unwrap();
        assert!(sizes.matches(
            "file submissions limited to",
            "mb",
            std::iter::empty(),
            false
        ));
        assert!(!sizes.matches(
            "file submissions limited to",
            "item",
            std::iter::empty(),
            false
        ));
        assert!(Request::new(r#"How many books can I "renew"?"#).is_none());
        assert!(Request::new("book renewals").is_none());
    }

    #[test]
    fn semantic_vocabulary_keeps_an_independent_fact_beside_a_version_anchor() {
        let query = "How many books can I renew and what changed under v6.2?";
        let changes = "## Changes under v6.2\n\nBorrowers can use a sponsor.";
        let read = |scope: &str, ask: &str| {
            let doc = format!("# Books\n\n## {scope}\n\n{RULE}\n\n{SCOPE}\n\n{changes}");
            let (text, _) = focused_projection(&doc, ask, 800, true).unwrap();
            assert!(text.contains(changes), "{text}");
            text.contains(RULE) && text.contains(SCOPE)
        };
        assert!(read("Terms", query));
        assert!(!read("Terms v6.1", query));
        assert!(!read("Terms", "How many books can I renew under v6.2?"));
    }

    #[test]
    fn semantic_vocabulary_needs_a_local_subject_and_preserves_the_rule() {
        let prompt = QUERY.replace("can", "may");
        let faq = format!("## FAQ\n\n{prompt}");
        let doc = |topic: &str, before: &str, heading: &str, intro: &str| {
            format!("# {topic}\n\n{before}\n\n## {heading}\n\n{intro}\n\n{RULE}\n\n{SCOPE}")
        };
        for intro in ["".into(), "Background information.\n\n".repeat(120)] {
            let text = doc("Library access", &faq, "Terms", &intro);
            let (out, truncated) = focused_projection(&text, QUERY, 400, true).unwrap();
            assert!(
                out.contains(RULE) && out.contains(SCOPE) && out.len() <= 400,
                "{out}"
            );
            assert_eq!(truncated, !intro.is_empty());
        }
        for text in [
            doc("Books", &faq, "Memberships", ""),
            doc(
                "Library",
                "## Cards\n\nHow do card renewals work?",
                "Terms",
                "",
            ),
            doc("Library", &format!("{faq}\n\n# Facilities"), "Terms", ""),
            doc("Books", &faq, "Terms", "").replace(RULE, &format!("> {RULE}")),
            doc("Books", &faq, "Terms", "").replace(RULE, &format!("```\n{RULE}\n```")),
        ] {
            if let Some((out, _)) = focused_projection(&text, QUERY, 800, true) {
                assert!(!out.contains(RULE), "{out}");
            }
        }
    }
}
