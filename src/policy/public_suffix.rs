use std::collections::HashMap;
use std::io::Read;
use std::net::IpAddr;
use std::sync::OnceLock;

use flate2::read::GzDecoder;

const EMBEDDED_PSL_GZ: &[u8] = include_bytes!("../../data/public_suffix_list.txt.gz");

const FLAG_RULE: u8 = 1 << 0;
const FLAG_EXCEPTION: u8 = 1 << 1;
const NO_CHILD: u32 = u32::MAX;
const STACK_LABEL_CAP: usize = 16;

#[derive(Clone, Copy)]
struct FlatNode {
    edge_start: u32,
    wildcard_child: u32,
    edge_len: u16,
    flags: u8,
}

#[derive(Clone, Copy)]
struct FlatEdge {
    label_start: u32,
    child: u32,
    label_len: u16,
}

struct PublicSuffixTrie {
    nodes: Vec<FlatNode>,
    edges: Vec<FlatEdge>,
    labels: String,
}

#[derive(Default)]
struct BuildNode {
    flags: u8,
    wildcard_child: u32,
    children: Vec<((u32, u16), u32)>,
}

impl BuildNode {
    fn new() -> Self {
        Self {
            flags: 0,
            wildcard_child: NO_CHILD,
            children: Vec::new(),
        }
    }
}

struct TrieBuilder {
    nodes: Vec<BuildNode>,
    labels: String,
    intern: HashMap<String, (u32, u16)>,
    edge_lookup: HashMap<(u32, u32, u16), u32>,
}

impl TrieBuilder {
    fn new() -> Self {
        Self {
            nodes: vec![BuildNode::new()],
            labels: String::with_capacity(96 * 1024),
            intern: HashMap::with_capacity(8192),
            edge_lookup: HashMap::with_capacity(16384),
        }
    }

    fn intern_label(&mut self, label: &str) -> (u32, u16) {
        if let Some(&span) = self.intern.get(label) {
            return span;
        }
        let start = u32::try_from(self.labels.len()).expect("PSL label arena exceeds u32");
        let len = u16::try_from(label.len()).expect("PSL label exceeds u16");
        self.labels.push_str(label);
        let span = (start, len);
        self.intern.insert(label.to_owned(), span);
        span
    }

    fn insert_ascii_rule(&mut self, rule: &str, is_exception: bool) {
        if rule.bytes().any(|b| b.is_ascii_uppercase()) {
            let lower = rule.to_ascii_lowercase();
            self.insert_labels(lower.split('.').rev(), is_exception);
        } else {
            self.insert_labels(rule.split('.').rev(), is_exception);
        }
    }

    fn insert_labels<'a>(&mut self, rev_labels: impl Iterator<Item = &'a str>, is_exception: bool) {
        let mut idx = 0usize;
        for label in rev_labels {
            if label.is_empty() {
                return;
            }
            if label == "*" {
                let next_idx = if self.nodes[idx].wildcard_child != NO_CHILD {
                    self.nodes[idx].wildcard_child as usize
                } else {
                    let new_idx = self.nodes.len();
                    self.nodes.push(BuildNode::new());
                    self.nodes[idx].wildcard_child =
                        u32::try_from(new_idx).expect("PSL trie exceeds u32 nodes");
                    new_idx
                };
                idx = next_idx;
                continue;
            }
            let span = self.intern_label(label);
            let edge_key = (idx as u32, span.0, span.1);
            let next_idx = if let Some(&child) = self.edge_lookup.get(&edge_key) {
                child as usize
            } else {
                let new_idx = self.nodes.len();
                let new_u32 = u32::try_from(new_idx).expect("PSL trie exceeds u32 nodes");
                self.nodes.push(BuildNode::new());
                self.nodes[idx].children.push((span, new_u32));
                self.edge_lookup.insert(edge_key, new_u32);
                new_idx
            };
            idx = next_idx;
        }
        if is_exception {
            self.nodes[idx].flags |= FLAG_EXCEPTION;
        } else {
            self.nodes[idx].flags |= FLAG_RULE;
        }
    }

    fn finish(self) -> PublicSuffixTrie {
        let labels = self.labels;
        let total_edges: usize = self.nodes.iter().map(|n| n.children.len()).sum();
        let mut nodes = Vec::with_capacity(self.nodes.len());
        let mut edges = Vec::with_capacity(total_edges);

        for mut build in self.nodes {
            let edge_start = u32::try_from(edges.len()).expect("PSL edges exceed u32");
            let edge_len = u16::try_from(build.children.len()).expect("PSL fanout exceeds u16");
            build.children.sort_unstable_by(|&(a, _), &(b, _)| {
                let sa = &labels[a.0 as usize..a.0 as usize + a.1 as usize];
                let sb = &labels[b.0 as usize..b.0 as usize + b.1 as usize];
                sa.cmp(sb)
            });
            for ((label_start, label_len), child) in build.children {
                edges.push(FlatEdge {
                    label_start,
                    child,
                    label_len,
                });
            }
            nodes.push(FlatNode {
                edge_start,
                wildcard_child: build.wildcard_child,
                edge_len,
                flags: build.flags,
            });
        }

        PublicSuffixTrie {
            nodes,
            edges,
            labels,
        }
    }
}

impl PublicSuffixTrie {
    fn load() -> Self {
        let mut decoder = GzDecoder::new(EMBEDDED_PSL_GZ);
        let mut raw = String::new();
        decoder
            .read_to_string(&mut raw)
            .expect("embedded Mozilla Public Suffix List gzip must decode cleanly");

        let mut builder = TrieBuilder::new();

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
                builder.insert_ascii_rule(rule, is_exception);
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
                    builder.insert_ascii_rule(&joined, is_exception);
                }
                let utf8_lower = rule.to_lowercase();
                builder.insert_labels(utf8_lower.split('.').rev(), is_exception);
            }
        }
        builder.finish()
    }

    #[inline]
    fn find_exact_child(&self, node: FlatNode, label: &str) -> Option<u32> {
        let start = node.edge_start as usize;
        let slice = &self.edges[start..start + usize::from(node.edge_len)];
        slice
            .binary_search_by(|edge| {
                let edge_start = edge.label_start as usize;
                let edge_label = &self.labels[edge_start..edge_start + usize::from(edge.label_len)];
                edge_label.cmp(label)
            })
            .ok()
            .map(|pos| slice[pos].child)
    }

    /// Evaluate the prevailing Public Suffix List rule against reversed labels (TLD-first).
    /// Returns the number of labels belonging to the public suffix.
    fn suffix_label_count(&self, rev_labels: &[&str]) -> usize {
        let mut best_exception: Option<usize> = None;
        let mut best_rule: Option<usize> = None;

        // Explore exact and wildcard branches with a small stack (zero-alloc for <= 16 labels).
        let mut stack_buf = [(0u32, 0usize); 32];
        let mut stack_len = 1usize;
        let mut overflow: Vec<(u32, usize)> = Vec::new();

        while let Some((node_idx, depth)) = if let Some(item) = overflow.pop() {
            Some(item)
        } else if stack_len > 0 {
            stack_len -= 1;
            Some(stack_buf[stack_len])
        } else {
            None
        } {
            let node = self.nodes[node_idx as usize];
            if depth > 0 {
                if (node.flags & FLAG_EXCEPTION) != 0 {
                    best_exception = Some(best_exception.map_or(depth, |prev| prev.max(depth)));
                }
                if (node.flags & FLAG_RULE) != 0 {
                    best_rule = Some(best_rule.map_or(depth, |prev| prev.max(depth)));
                }
            }
            if depth >= rev_labels.len() {
                continue;
            }
            let label = rev_labels[depth];
            if node.wildcard_child != NO_CHILD {
                let item = (node.wildcard_child, depth + 1);
                if stack_len < stack_buf.len() {
                    stack_buf[stack_len] = item;
                    stack_len += 1;
                } else {
                    overflow.push(item);
                }
            }
            if let Some(child) = self.find_exact_child(node, label) {
                let item = (child, depth + 1);
                if stack_len < stack_buf.len() {
                    stack_buf[stack_len] = item;
                    stack_len += 1;
                } else {
                    overflow.push(item);
                }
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

    // Collect label start offsets on the stack for typical hosts (<= 16 labels)
    // so common lowercase lookups perform zero heap allocations.
    let mut stack_starts = [0usize; STACK_LABEL_CAP];
    let mut stack_labels = [""; STACK_LABEL_CAP];
    let mut count = 0usize;
    let mut overflow_starts: Vec<usize> = Vec::new();
    let mut overflow_labels: Vec<&str> = Vec::new();
    let mut needs_lowercase = false;

    let mut offset = 0usize;
    for part in host.split('.') {
        if part.is_empty() {
            return None;
        }
        if part.bytes().any(|b| b.is_ascii_uppercase()) {
            needs_lowercase = true;
        }
        if count < STACK_LABEL_CAP && overflow_labels.is_empty() {
            stack_starts[count] = offset;
            stack_labels[count] = part;
            count += 1;
        } else {
            if overflow_labels.is_empty() {
                overflow_starts.extend_from_slice(&stack_starts[..count]);
                overflow_labels.extend_from_slice(&stack_labels[..count]);
            }
            overflow_starts.push(offset);
            overflow_labels.push(part);
        }
        offset += part.len() + 1;
    }

    let (starts, labels): (&[usize], &mut [&str]) = if overflow_labels.is_empty() {
        (&stack_starts[..count], &mut stack_labels[..count])
    } else {
        (&overflow_starts, &mut overflow_labels)
    };

    // Reject single-label hosts and all-numeric TLDs (e.g. decimal IPv4 shorthand).
    if labels.len() < 2 || labels.last()?.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    labels.reverse();
    let suffix_len = if needs_lowercase {
        let lowered_storage: Vec<String> = labels.iter().map(|s| s.to_ascii_lowercase()).collect();
        let refs: Vec<&str> = lowered_storage.iter().map(String::as_str).collect();
        global_trie().suffix_label_count(&refs)
    } else {
        global_trie().suffix_label_count(labels)
    };

    let total_labels = starts.len();
    if suffix_len == 0 || suffix_len >= total_labels {
        return None;
    }
    let registrable_label_idx = total_labels - (suffix_len + 1);
    Some(&host[starts[registrable_label_idx]..])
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
        // Mixed-case host preserves original casing in returned slice.
        assert_eq!(
            registrable_domain("DOCS.Example.CO.UK"),
            Some("Example.CO.UK")
        );
        // Deep subdomain chain (> STACK_LABEL_CAP) exercises overflow Vec path.
        let deep = format!(
            "{}example.co.uk",
            (0..20).map(|i| format!("l{i}.")).collect::<String>()
        );
        assert_eq!(registrable_domain(&deep), Some("example.co.uk"));
    }
}
