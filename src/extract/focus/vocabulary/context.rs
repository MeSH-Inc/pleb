//! Match the clock being asked about to the rule's event, object and scope.
//! The interpretation is local to retrieval. Never rewrite source claims.
use super::{duration, Measure, Request};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Meaning {
    Booking,
    Pending,
    Home,
    Local,
    Ambiguous,
}

fn words(text: &str) -> impl DoubleEndedIterator<Item = &str> {
    text.split_whitespace()
        .map(|w| w.trim_matches(['.', ',', ':', '?', '？', '(', ')']))
}

fn singular(word: &str) -> &str {
    word.strip_suffix('s').unwrap_or(word)
}

fn space(word: &str) -> bool {
    matches!(
        singular(word),
        "workspace"
            | "desk"
            | "workstation"
            | "room"
            | "meeting-room"
            | "study-room"
            | "studio"
            | "seat"
            | "booth"
            | "carrel"
    )
}

fn device(word: &str) -> bool {
    matches!(
        singular(word),
        "tablet"
            | "laptop"
            | "computer"
            | "device"
            | "camera"
            | "projector"
            | "chromebook"
            | "hotspot"
            | "reader"
    )
}

// A phrase must occupy whole words. "Reservation site" does not mean "on site".
fn mentions(text: &str, cues: &[&str]) -> bool {
    cues.iter().any(|cue| {
        text.match_indices(cue).any(|(i, _)| {
            !text[..i].ends_with(char::is_alphanumeric)
                && !text[i + cue.len()..].starts_with(char::is_alphanumeric)
        })
    })
}

// Keep compound objects intact. A meeting room and an unspecified room
// are distinct subjects even though they share their last word.
fn compound(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains("meeting room") || text.contains("study room") {
        text.replace("meeting room", "meeting-room")
            .replace("study room", "study-room")
            .into()
    } else {
        text.into()
    }
}

fn restricted(text: &str) -> bool {
    mentions(
        text,
        &[
            "no off-site use",
            "no offsite use",
            "no home use",
            "cannot be taken home",
            "cannot take home",
            "no take-home",
            "not for home use",
            "must be used on site",
            "must be used in the library",
            "may not be taken home",
            "must not be taken home",
            "must not leave the building",
            "must not leave the library",
            "cannot leave the library",
            "must stay on site",
            "must remain on site",
            "must stay in the library",
            "must remain in the library",
        ],
    )
}

// A short, separate restriction belongs to the adjacent duration. Keep it
// in the comparison key as well as the rendered passage.
pub(in crate::extract) fn location_restriction(text: &str) -> bool {
    if text.len() > 256 || text.contains(['\n', '\r']) || text.contains(". ") {
        return false;
    }
    let label = text.trim_end_matches(['.', ':']).to_ascii_lowercase();
    if !["home", "site", "library", "building"]
        .iter()
        .any(|word| label.contains(word))
    {
        return false;
    }
    let label = label.strip_prefix("for ").unwrap_or(&label);
    matches!(
        label,
        "on-site use only"
            | "on site use only"
            | "in-library use only"
            | "library use only"
            | "use in the library only"
            | "on-site only"
            | "off-site use only"
            | "home use only"
    ) || restricted(label)
}

fn location(text: &str) -> Option<Meaning> {
    if restricted(text) {
        return Some(Meaning::Local);
    }
    let local = mentions(
        text,
        &[
            "on-site",
            "on site",
            "onsite",
            "in-library",
            "in the library",
            "in the reading room",
            "library use only",
            "on premises",
            "on the premises",
            "in-house",
        ],
    );
    let home = mentions(
        text,
        &[
            "off-site",
            "off site",
            "offsite",
            "home",
            "outside the library",
        ],
    );
    match (local, home) {
        (true, false) => Some(Meaning::Local),
        (false, true) => Some(Meaning::Home),
        (true, true) => Some(Meaning::Ambiguous),
        _ => None,
    }
}

fn pending(text: &str) -> bool {
    let mut words = words(text);
    while let Some(token) = words.next() {
        if token == "unconfirmed" {
            return true;
        }
        if matches!(
            token,
            "before" | "pending" | "until" | "unless" | "awaiting" | "to"
        ) {
            let next = words.find(|w| !matches!(*w, "i" | "you" | "we" | "the"));
            if matches!(
                next,
                Some(
                    "confirm"
                        | "confirmed"
                        | "confirming"
                        | "confirmation"
                        | "pay"
                        | "paying"
                        | "payment"
                        | "checkout"
                        | "check-in"
                )
            ) {
                return true;
            }
        }
    }
    false
}

// Accept only a whole object. A "staff tablet" is more specific than a
// tablet, and "tablet case" and "workspace hold reminder" have other heads.
fn whole_object(tokens: &[&str], pos: usize, verb: &str) -> bool {
    let before = tokens[..pos].last().copied().unwrap_or_default();
    let after = match &tokens[pos + 1..] {
        ["hold" | "holds" | "reservation" | "booking" | "loan" | "loans" | "session"
        | "sessions" | "use", rest @ ..] => rest,
        rest => rest,
    };
    let article = matches!(before, "a" | "an" | "the" | "my" | "our" | "this");
    let auxiliary = matches!(before, "can" | "may" | "is" | "are" | "do" | "does" | "be");
    let place = matches!(
        before,
        "on-site" | "in-library" | "off-site" | "take-home" | "home" | "onsite" | "offsite"
    );
    let prep = matches!(before, "of" | "for" | "on" | "out");
    (article || auxiliary || place || prep || before == verb)
        && after.first().is_none_or(|w| {
            let prep = matches!(
                *w,
                "for"
                    | "on"
                    | "in"
                    | "to"
                    | "at"
                    | "under"
                    | "before"
                    | "pending"
                    | "until"
                    | "after"
            );
            let place = matches!(
                *w,
                "home" | "off-site" | "offsite" | "on-site" | "onsite" | "outside"
            );
            prep || place
                || matches!(
                    *w,
                    "be" | "is" | "are" | "held" | "last" | "expire" | "expires"
                )
        })
}

impl Meaning {
    pub(super) fn request(clause: &str) -> Option<Request> {
        use Meaning::*;
        // "Reading room" here names the location, not a second object.
        let normalized = compound(clause);
        let tokens: Vec<_> = words(&normalized).collect();
        let mut objects = tokens.iter().copied().enumerate().filter(|&(i, w)| {
            device(w) || space(w) && !(w == "room" && i > 0 && tokens[i - 1] == "reading")
        });
        let (pos, object) = objects.next()?;
        let has = |s| tokens.contains(&s);
        let wait = pending(clause);
        let expires = has("expire") || has("expires") || has("expiry") || has("expiration");
        if clause.starts_with("when ") && !(expires && (has("hold") || has("holds"))) {
            return None;
        }
        let (mut meaning, verb) = if space(object) {
            let hold = tokens
                .iter()
                .position(|w| matches!(*w, "hold" | "holds" | "held" | "holding"));
            if wait && (hold.is_some() || has("reservation") || has("booking")) {
                (Pending, hold.map_or("confirm", |i| tokens[i]))
            } else if let Some(i) = hold {
                let sense =
                    if expires || has("last") || has("lasts") || tokens.get(i + 1) == Some(&"on") {
                        Pending
                    } else if i < pos
                        && !has("held")
                        && tokens[i + 1..pos]
                            .iter()
                            .all(|w| matches!(*w, "a" | "the" | "my" | "our"))
                    {
                        Booking
                    } else {
                        Ambiguous
                    };
                (sense, tokens[i])
            } else {
                let verb = tokens.iter().copied().find(|w| {
                    matches!(
                        *w,
                        "reserve" | "reserved" | "book" | "booked" | "booking" | "reservation"
                    )
                })?;
                (Booking, verb)
            }
        } else {
            let verb = tokens.iter().copied().find(|w| {
                matches!(
                    *w,
                    "take"
                        | "taken"
                        | "bring"
                        | "brought"
                        | "borrow"
                        | "borrowed"
                        | "use"
                        | "used"
                        | "keep"
                        | "kept"
                        | "loan"
                        | "loans"
                        | "session"
                        | "sessions"
                        | "check"
                        | "checked"
                )
            })?;
            let sense = match location(clause) {
                Some(place) => place,
                None if matches!(
                    verb,
                    "use" | "used" | "take" | "taken" | "bring" | "brought"
                ) =>
                {
                    Ambiguous
                }
                // Preserve the ordinary borrowing and checkout rules.
                None => return None,
            };
            (sense, verb)
        };
        // Object modifiers and time to perform an action need their own evidence.
        if objects.next().is_some()
            || mentions(
                clause,
                &["it take", "it takes", "without taking", "without bringing"],
            )
            || matches!(verb, "check" | "checked") && !has("out")
            || !whole_object(&tokens, pos, verb)
        {
            meaning = Ambiguous;
        }
        Some(Request {
            verb: verb.to_owned(),
            noun: match meaning {
                Booking => "reservation",
                Pending => "hold",
                _ => "loan",
            },
            topics: vec![object.to_owned()],
            measure: Measure::Duration,
            meaning: Some(meaning),
        })
    }

    pub(super) fn matches<'a>(
        self,
        object: &str,
        subject: &'a str,
        predicate: &'a str,
        scope: &'a str,
        headings: impl Iterator<Item = &'a str>,
    ) -> bool {
        use Meaning::*;
        if self == Ambiguous || !duration(predicate.split_whitespace().next().unwrap_or_default()) {
            return false;
        }
        let Some(phrase) = [
            " limited to",
            " expire in",
            " expires in",
            " last",
            " lasts",
            " for",
        ]
        .iter()
        .find_map(|end| subject.strip_suffix(end)) else {
            return false;
        };
        let mut place = None;
        let mut waiting = false;
        let mut heading_matches = None;
        let lower = scope.to_ascii_lowercase();
        let mut context = |name: &str| {
            if space(object) {
                waiting |= pending(name);
            } else if let Some(next) = location(name) {
                place = Some(if place.is_some_and(|p| p != next) {
                    Ambiguous
                } else {
                    next
                });
            }
        };
        context(subject);
        context(predicate);
        context(&lower);
        for name in headings {
            context(name);
            if heading_matches.is_none() && words(name).any(|w| space(w) || device(w)) {
                let name = compound(name);
                let mut parts = words(&name);
                let item = parts.next().unwrap_or_default();
                heading_matches = Some(
                    singular(item) == singular(object)
                        && parts.next().is_none_or(|w| {
                            matches!(
                                singular(w),
                                "booking" | "reservation" | "loan" | "hold" | "checkout" | "use"
                            )
                        })
                        && parts.next().is_none(),
                );
            }
        }
        // Keep the full subject after removing only syntax and location labels.
        // A modifier in "tablet case loans" or "workspace hold reminders"
        // supplies neither the right object nor the right event.
        let phrase = phrase
            .strip_suffix(" in the reading room")
            .or_else(|| phrase.strip_suffix(" in the library"))
            .unwrap_or(phrase);
        let phrase = compound(phrase);
        let terms: Vec<_> = words(&phrase)
            .filter(|w| {
                !matches!(
                    *w,
                    "a" | "an"
                        | "the"
                        | "you"
                        | "may"
                        | "can"
                        | "is"
                        | "are"
                        | "be"
                        | "on-site"
                        | "onsite"
                        | "in-library"
                        | "take-home"
                        | "off-site"
                        | "offsite"
                        | "at"
                        | "home"
                )
            })
            .collect();
        let terms = match terms.as_slice() {
            [rest @ .., "on" | "off", "site"] | ["on" | "off", "site", rest @ ..] => rest,
            terms => terms,
        };
        let (item, event) = match terms {
            [verb @ ("borrow" | "take" | "use" | "keep" | "book" | "reserve"), item]
                if subject.ends_with(" for") =>
            {
                (*item, *verb)
            }
            [item, event] => (*item, *event),
            [event, "of" | "on" | "for", item] | [event, "period" | "periods", "for", item] => {
                (*item, *event)
            }
            [item, event, "period" | "periods"] => (*item, *event),
            [event] if heading_matches == Some(true) => (object, *event),
            _ => return false,
        };
        if singular(item) != singular(object) {
            return false;
        }
        match singular(event) {
            "hold" => self == Pending,
            "held" => self == Pending && waiting,
            "booking" | "reservation" | "book" | "reserve" | "booked" | "reserved" => {
                self == if waiting { Pending } else { Booking }
            }
            "loan" | "checkout" | "borrow" | "borrowed" => place.unwrap_or(Home) == self,
            "use" | "used" | "session" | "usage" | "taken" | "take" | "keep" => place == Some(self),
            _ => false,
        }
    }
}
