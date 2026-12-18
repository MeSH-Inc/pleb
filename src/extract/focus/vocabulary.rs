//! Relate an English action to the subject of a measured rule. This is
//! retrieval evidence only. Never rewrite text or merge two assertion keys.
use super::{interrogative, light_stem, question_clauses, scoring_terms, SectionBlock};
use crate::extract::claims;

// A closed set of event nouns. Removing arbitrary suffixes would conflate
// unrelated words and expanding every synonym would change literal queries.
fn action(word: &str) -> Option<&'static str> {
    Some(match word {
        "renew" => "renewal",
        "rent" => "rental",
        "reserve" => "reservation",
        "extend" => "extension",
        "submit" => "submission",
        "withdraw" => "withdrawal",
        "approve" => "approval",
        "remove" => "removal",
        "apply" => "application",
        "cancel" => "cancellation",
        "deliver" => "delivery",
        "register" => "registration",
        "reimburse" => "reimbursement",
        "ship" => "shipment",
        "store" => "storage",
        "pay" => "payment",
        "publish" => "publication",
        "delete" => "deletion",
        _ => return None,
    })
}

fn duration(word: &str) -> bool {
    matches!(
        word.trim_end_matches('s'),
        "second" | "minute" | "hour" | "day" | "week" | "month" | "year"
    )
}

enum Measure {
    Duration,
    Count,
    Unit(String),
}

impl Measure {
    // The numerator determines the answer type. "How many books per
    // week" asks for a count even though a time unit appears later.
    fn requested(clause: &str) -> Option<Self> {
        if clause.starts_with("how long ") {
            return Some(Self::Duration);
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
}

impl Request {
    pub(in crate::extract) fn new(query: &str) -> Option<Self> {
        if query.contains('"') || !interrogative(query) {
            return None;
        }
        let (first, second) = question_clauses(query).unwrap_or((query, ""));
        let mut candidates = [first, second].into_iter().filter_map(|clause| {
            let measure = Measure::requested(&clause.trim_start().to_ascii_lowercase())?;
            let terms = scoring_terms(clause);
            let mut verbs = terms.iter().filter_map(|w| Some((w, action(w)?)));
            let (verb, noun) = verbs.next()?;
            if verbs.next().is_some() {
                return None;
            }
            let topics: Vec<_> = terms
                .iter()
                .filter(|term| {
                    *term != verb
                        && !matches!(term.as_str(), "many" | "long" | "each" | "per" | "every")
                        && !duration(term)
                })
                .cloned()
                .collect();
            (!topics.is_empty()).then(|| Self {
                verb: verb.clone(),
                noun,
                topics,
                measure,
            })
        });
        let only = candidates.next()?;
        candidates.next().is_none().then_some(only)
    }

    fn topic(&self, word: &str) -> bool {
        let stem = light_stem(word).into_cow();
        self.topics
            .iter()
            .any(|term| light_stem(term).into_cow() == stem)
    }

    fn noun(&self, word: &str) -> bool {
        light_stem(word).into_cow() == self.noun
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
        if let Some((event, object)) = phrase
            .split_once(" of ")
            .or_else(|| phrase.split_once(" for "))
        {
            return self.noun(event) && object.split_whitespace().all(|word| self.topic(word));
        }
        if let Some((object, event)) = phrase.rsplit_once(' ') {
            return self.noun(event) && object.split_whitespace().all(|word| self.topic(word));
        }
        if !self.noun(phrase) {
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
                            "access"
                                | "guide"
                                | "handbook"
                                | "information"
                                | "policies"
                                | "services"
                        ));
            }
        }
        sibling_prompt
    }

    fn prompt(&self, section: &SectionBlock<'_>) -> bool {
        if !super::question_only(&section.heading, &section.body, None) {
            return false;
        }
        let mut action = false;
        let mut topic = false;
        for text in [&section.heading, &section.body] {
            super::for_each_term_span(&super::markdown_visible_text_cow(text), |_, _, word| {
                action |= word == self.verb;
                topic |= self.topic(word);
            });
        }
        action && topic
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
        if !content.split(|c: char| !c.is_ascii_alphabetic()).any(|w| {
            w.get(..prefix.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
        }) {
            return false;
        }
        let mut matched = false;
        let mut previous = None;
        let bonus = scores.iter().copied().fold(0., f64::max) + 1.;
        claims::visit(content, None, |fact| {
            let [start, end] = fact.span;
            let pos = sections.partition_point(|section| section.start <= start);
            let Some(i) = pos.checked_sub(1) else { return };
            if sections[i].measured.is_some() {
                return;
            }
            // A neutral section immediately answering a matching FAQ on
            // the same page can inherit the question's object.
            if previous.is_none_or(|(index, _)| index != i) {
                let prompt = sections[i].level == 2
                    && i > 0
                    && sections[i - 1].level == 2
                    && self.prompt(&sections[i - 1]);
                previous = Some((i, prompt));
            }
            if fact
                .key
                .answers(self, previous.is_some_and(|(_, prompt)| prompt))
            {
                scores[i] = scores[i].max(bonus);
                sections[i].measured = Some(&content[start..end]);
                matched = true;
            }
        });
        matched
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
