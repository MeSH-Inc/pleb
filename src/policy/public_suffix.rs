use std::collections::HashMap;
use std::io::Read;
use std::net::IpAddr;
use std::sync::OnceLock;

use flate2::read::GzDecoder;

const EMBEDDED_PSL_GZ: &[u8] = include_bytes!("../../data/public_suffix_list.txt.gz");

#[derive(Default)]
struct TrieNode {
    is_rule: bool,
    is_exception: bool,
    children: HashMap<Box<str>, u32>,
}

struct PublicSuffixTrie {
    nodes: Vec<TrieNode>,
}

impl PublicSuffixTrie {
    fn load() -> Self {
        let mut decoder = GzDecoder::new(EMBEDDED_PSL_GZ);
        let mut raw = String::new();
        decoder
            .read_to_string(&mut raw)
            .expect("embedded Mozilla Public Suffix List gzip must decode cleanly");

        let mut trie = Self {
            nodes: vec![TrieNode::default()],
        };

        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") {
                continue;
            }
            let (is_exception, rule) = match trimmed.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, trimmed),
            };
            if rule.is_ascii() {
                trie.insert_ascii_rule(rule, is_exception);
            } else {
                // Insert both punycode (UTS46) and lowercased UTF-8 forms so
                // canonical ASCII/punycode hosts and raw IDN inputs match identically.
                let mut puny_labels: Vec<String> = Vec::new();
                let mut ok = true;
                for label in rule.split('.') {
                    if label == "*" {
                        puny_labels.push("*".to_string());
                    } else if label.is_ascii() {
                        puny_labels.push(label.to_ascii_lowercase());
                    } else if let Ok(ascii) = idna::domain_to_ascii(label) {
                        puny_labels.push(ascii.to_ascii_lowercase());
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let joined = puny_labels.join(".");
                    trie.insert_ascii_rule(&joined, is_exception);
                }
                let utf8_lower = rule.to_lowercase();
                trie.insert_labels(utf8_lower.split('.').rev(), is_exception);
            }
        }
        trie
    }

    fn insert_ascii_rule(&mut self, rule: &str, is_exception: bool) {
        let lower = rule.to_ascii_lowercase();
        self.insert_labels(lower.split('.').rev(), is_exception);
    }

    fn insert_labels<'a>(&mut self, rev_labels: impl Iterator<Item = &'a str>, is_exception: bool) {
        let mut idx = 0usize;
        for label in rev_labels {
            if label.is_empty() {
                return;
            }
            let next_idx = if let Some(&child) = self.nodes[idx].children.get(label) {
                child as usize
            } else {
                let new_idx = self.nodes.len();
                self.nodes.push(TrieNode::default());
                self.nodes[idx]
                    .children
                    .insert(label.into(), new_idx as u32);
                new_idx
            };
            idx = next_idx;
        }
        if is_exception {
            self.nodes[idx].is_exception = true;
        } else {
            self.nodes[idx].is_rule = true;
        }
    }

    /// Evaluate the prevailing Public Suffix List rule against reversed labels (TLD-first).
    /// Returns the number of labels belonging to the public suffix.
    fn suffix_label_count(&self, rev_labels: &[&str]) -> usize {
        let mut best_exception: Option<usize> = None;
        let mut best_rule: Option<usize> = None;

        // Explore exact and wildcard branches with an explicit small stack.
        let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
        while let Some((node_idx, depth)) = stack.pop() {
            let node = &self.nodes[node_idx];
            if depth > 0 {
                if node.is_exception {
                    best_exception = Some(best_exception.map_or(depth, |prev| prev.max(depth)));
                }
                if node.is_rule {
                    best_rule = Some(best_rule.map_or(depth, |prev| prev.max(depth)));
                }
            }
            if depth >= rev_labels.len() {
                continue;
            }
            let label = rev_labels[depth];
            if let Some(&child) = node.children.get("*") {
                stack.push((child as usize, depth + 1));
            }
            if let Some(&child) = node.children.get(label) {
                stack.push((child as usize, depth + 1));
            }
        }

        // PSL precedence:
        // 1. Exception rule (`!www.ck`) wins and removes its leftmost label from the suffix.
        // 2. Longest matching normal/wildcard rule (`co.uk`, `*.ck`).
        // 3. Implicit `*` fallback (TLD itself = 1 label).
        if let Some(exc_len) = best_exception {
            exc_len.saturating_sub(1)
        } else {
            best_rule.unwrap_or(1)
        }
    }
}

fn global_trie() -> &'static PublicSuffixTrie {
    static TRIE: OnceLock<PublicSuffixTrie> = OnceLock::new();
    TRIE.get_or_init(PublicSuffixTrie::load)
}

/// Returns the registrable domain (`eTLD+1`) for `host` according to the embedded
/// Mozilla Public Suffix List (ICANN + PRIVATE sections, wildcards, and exceptions).
///
/// Returns `None` if `host` is an IP literal, syntactically empty/malformed, has only
/// one label, or is itself a public suffix (e.g. `co.uk`, `github.io`, `foo.ck`).
pub fn registrable_domain(host: &str) -> Option<&str> {
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') {
        return None;
    }
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if unbracketed.parse::<IpAddr>().is_ok() {
        return None;
    }

    // Collect label start offsets so we can return a zero-allocation slice of `host`.
    let mut label_starts: Vec<usize> = Vec::with_capacity(8);
    let mut lowered_storage: Vec<String> = Vec::new();
    let mut rev_raw: Vec<&str> = Vec::with_capacity(8);
    let mut needs_lowercase = false;

    let mut offset = 0usize;
    for part in host.split('.') {
        if part.is_empty() {
            return None;
        }
        if part.bytes().any(|b| b.is_ascii_uppercase()) {
            needs_lowercase = true;
        }
        label_starts.push(offset);
        rev_raw.push(part);
        offset += part.len() + 1;
    }

    // Reject single-label hosts and all-numeric TLDs (e.g. decimal IPv4 shorthand).
    if rev_raw.len() < 2 || rev_raw.last()?.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    rev_raw.reverse();
    let suffix_len = if needs_lowercase {
        lowered_storage.extend(rev_raw.iter().map(|s| s.to_ascii_lowercase()));
        let refs: Vec<&str> = lowered_storage.iter().map(String::as_str).collect();
        global_trie().suffix_label_count(&refs)
    } else {
        global_trie().suffix_label_count(&rev_raw)
    };

    let total_labels = label_starts.len();
    if suffix_len == 0 || suffix_len >= total_labels {
        return None;
    }
    let registrable_label_idx = total_labels - (suffix_len + 1);
    Some(&host[label_starts[registrable_label_idx]..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registrable_domain_handles_icann_private_wildcards_exceptions_and_idn() {
        assert_eq!(registrable_domain("example.com"), Some("example.com"));
        assert_eq!(registrable_domain("docs.example.com"), Some("example.com"));
        assert_eq!(
            registrable_domain("a.b.example.co.uk"),
            Some("example.co.uk")
        );
        assert_eq!(registrable_domain("co.uk"), None);
        assert_eq!(registrable_domain("com"), None);

        // PRIVATE section suffixes.
        assert_eq!(registrable_domain("github.io"), None);
        assert_eq!(registrable_domain("user.github.io"), Some("user.github.io"));
        assert_eq!(registrable_domain("workers.dev"), None);
        assert_eq!(registrable_domain("s3.amazonaws.com"), None);
        assert_eq!(registrable_domain("us-east-1.compute.amazonaws.com"), None);
        assert_eq!(
            registrable_domain("ec2.us-east-1.compute.amazonaws.com"),
            Some("ec2.us-east-1.compute.amazonaws.com")
        );

        // Wildcard (`*.ck`) and exception (`!www.ck`) rules.
        assert_eq!(registrable_domain("foo.ck"), None);
        assert_eq!(registrable_domain("bar.foo.ck"), Some("bar.foo.ck"));
        assert_eq!(registrable_domain("www.ck"), Some("www.ck"));
        assert_eq!(registrable_domain("sub.www.ck"), Some("www.ck"));

        // Punycode IDN suffix (`xn--fiqs8s` = `.中国`).
        assert_eq!(registrable_domain("xn--fiqs8s"), None);
        assert_eq!(
            registrable_domain("sub.example.xn--fiqs8s"),
            Some("example.xn--fiqs8s")
        );

        // IP literals, empty labels, single labels, and unknown TLDs.
        assert_eq!(registrable_domain("127.0.0.1"), None);
        assert_eq!(registrable_domain("[::1]"), None);
        assert_eq!(registrable_domain("localhost"), None);
        assert_eq!(registrable_domain(".example.com"), None);
        assert_eq!(registrable_domain("example.com."), None);
        assert_eq!(
            registrable_domain("sub.example.unknowntld"),
            Some("example.unknowntld")
        );
    }
}
