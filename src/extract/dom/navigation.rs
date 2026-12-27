//! Bounded link discovery. Keep independent mirror lanes so a long menu
//! encountered first cannot consume the article's entire navigation budget.
use super::{LinkPriority, Url};
use crate::extract::url::{normalize_crawl_url, ResolvedUrl, UrlBudget};
use std::collections::HashMap;

type Link = (Url, Option<String>, LinkPriority);
const MIRROR_COUNT: usize = 256;
const MIRROR_BYTES: usize = 32 * 1024;
const NAVIGATION_BYTES: usize = 2 * 1024 * 1024;
const NAVIGATION_COUNT: usize = 16_384;

#[derive(Default)]
pub(crate) struct NavigationOutput {
    pub(crate) links: Vec<Link>,
    pub(crate) omitted: bool,
}

#[derive(Default, Copy, Clone)]
struct Lane {
    count: usize,
    wire_bytes: usize,
}

#[derive(Default)]
pub(crate) struct Navigation {
    urls: UrlBudget,
    seen: HashMap<String, usize>,
    links: Vec<Link>,
    mirror: bool,
    lanes: [Lane; 3],
}

impl Navigation {
    pub(crate) fn mirror() -> Self {
        Self {
            mirror: true,
            ..Default::default()
        }
    }

    pub(crate) fn add(
        &mut self,
        raw: &str,
        base: &Url,
        priority: LinkPriority,
        label: impl FnOnce() -> Option<String>,
    ) {
        if raw.is_empty() || raw.starts_with('#') {
            return;
        }
        let ResolvedUrl::Resolved(cleaned) = self.urls.resolve(raw, base) else {
            return;
        };
        if let Ok(url) = Url::parse(&cleaned) {
            self.insert(url, priority, label);
        }
    }

    pub(crate) fn merge(&mut self, links: impl IntoIterator<Item = Link>) {
        for (url, title, priority) in links {
            if self.urls.permits_raw(url.as_str()) && self.urls.retain(4 * url.as_str().len() + 2) {
                self.insert(url, priority, || title);
            }
        }
    }

    fn lane(&self, priority: LinkPriority) -> usize {
        if !self.mirror {
            return 0;
        }
        match priority {
            LinkPriority::Content => 0,
            LinkPriority::Normal => 1,
            LinkPriority::Chrome => 2,
        }
    }

    fn insert(&mut self, url: Url, priority: LinkPriority, label: impl FnOnce() -> Option<String>) {
        if !matches!(url.scheme(), "http" | "https") {
            return;
        }
        let norm = normalize_crawl_url(&url);
        let mut pending = self.lanes;
        let index = self.seen.get(&norm).copied();
        let (candidate, title, priority) = if let Some(index) = index {
            let (original, current, best) = &self.links[index];
            if priority >= *best && current.is_some() {
                return;
            }
            let old = &mut pending[self.lane(*best)];
            old.count -= 1;
            old.wire_bytes -= wire_size(original, current.as_deref(), *best);
            // Promote the title with its landmark while preserving the
            // original destination and stable encounter order.
            (
                original,
                label().or_else(|| current.clone()),
                priority.min(*best),
            )
        } else {
            (&url, label(), priority)
        };
        let lane = &mut pending[self.lane(priority)];
        lane.count += 1;
        lane.wire_bytes += wire_size(candidate, title.as_deref(), priority);
        if (self.mirror && (lane.count > MIRROR_COUNT || lane.wire_bytes + 1 > MIRROR_BYTES))
            || lane.count > NAVIGATION_COUNT
            || lane.wire_bytes + 1 > NAVIGATION_BYTES
        {
            self.urls.omit();
            return;
        }
        self.lanes = pending;
        if let Some(index) = index {
            self.links[index].1 = title;
            self.links[index].2 = priority;
        } else {
            self.seen.insert(norm, self.links.len());
            self.links.push((url, title, priority));
        }
    }

    pub(crate) fn finish(mut self) -> NavigationOutput {
        self.links.sort_by_key(|link| link.2);
        if self.mirror {
            let mut remaining = MIRROR_BYTES - 1;
            let kept = self
                .links
                .iter()
                .take(MIRROR_COUNT)
                .take_while(|(url, title, priority)| {
                    let Some(left) =
                        remaining.checked_sub(wire_size(url, title.as_deref(), *priority))
                    else {
                        return false;
                    };
                    remaining = left;
                    true
                })
                .count();
            if kept != self.links.len() {
                self.urls.omit();
                self.links.truncate(kept);
            }
        }
        NavigationOutput {
            links: self.links,
            omitted: self.urls.omitted(),
        }
    }
}

/// Count actual JSON escaping without building a second serialized vector.
/// Each tuple pays one separator, and the caller reserves one framing byte.
fn wire_size(url: &Url, title: Option<&str>, priority: LinkPriority) -> usize {
    crate::extract::url::wire_size(&(url.as_str(), title, priority)) + 1
}
