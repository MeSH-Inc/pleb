use std::collections::HashMap;
use std::io::Read;
use std::net::IpAddr;
use std::sync::OnceLock;

use flate2::read::GzDecoder;

const EMBEDDED_PSL_GZ: &[u8] = include_bytes!("../../data/public_suffix_list.txt.gz");

const FLAG_RULE: u8 = 1 << 0;
const FLAG_EXCEPTION: u8 = 1 << 1;
const FLAG_WILDCARD: u8 = 1 << 2;
const STACK_LABEL_CAP: usize = 16;

#[derive(Clone, Copy)]
struct FlatNode {
    edge_start: u32,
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
    children: Vec<((u32, u16), u32)>,
}

impl BuildNode {
    fn new() -> Self {
        Self {
            flags: 0,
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

    fn insert_labels<'a>(
        &mut self,
        mut rev_labels: impl Iterator<Item = &'a str>,
        is_exception: bool,
    ) {
        let mut idx = 0usize;
        while let Some(label) = rev_labels.next() {
            if label.is_empty() {
                return;
            }
            if label == "*" {
                assert!(
                    !is_exception && rev_labels.next().is_none(),
                    "PSL wildcard must only appear as the leftmost whole label of a non-exception rule"
                );
                self.nodes[idx].flags |= FLAG_WILDCARD;
                return;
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
        let mut node_idx = 0usize;

        for (depth, &label) in rev_labels.iter().enumerate() {
            let node = self.nodes[node_idx];
            if depth > 0 {
                if (node.flags & FLAG_EXCEPTION) != 0 {
                    best_exception = Some(depth);
                }
                if (node.flags & FLAG_RULE) != 0 {
                    best_rule = Some(depth);
                }
            }
            if (node.flags & FLAG_WILDCARD) != 0 {
                best_rule = Some(depth + 1);
            }
            let Some(child) = self.find_exact_child(node, label) else {
                node_idx = usize::MAX;
                break;
            };
            node_idx = child as usize;
        }
        if node_idx != usize::MAX {
            let node = self.nodes[node_idx];
            if (node.flags & FLAG_EXCEPTION) != 0 {
                best_exception = Some(rev_labels.len());
            }
            if (node.flags & FLAG_RULE) != 0 {
                best_rule = Some(rev_labels.len());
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

    #[test]
    fn flat_wildcard_flag_matches_every_embedded_psl_rule_and_exception() {
        let mut decoder = GzDecoder::new(EMBEDDED_PSL_GZ);
        let mut raw = String::new();
        decoder.read_to_string(&mut raw).unwrap();

        let mut exact_rules = std::collections::HashSet::<String>::new();
        let mut wildcard_parents = std::collections::HashSet::<String>::new();
        let mut exceptions = std::collections::HashSet::<String>::new();
        let mut sample_hosts = Vec::<String>::new();

        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") || !trimmed.is_ascii() {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix('!') {
                let lower = rest.to_ascii_lowercase();
                sample_hosts.push(lower.clone());
                sample_hosts.push(format!("sub.{lower}"));
                exceptions.insert(lower);
            } else if let Some(rest) = trimmed.strip_prefix("*.") {
                let parent = rest.to_ascii_lowercase();
                let sample = format!("zzsample99.{parent}");
                sample_hosts.push(sample.clone());
                sample_hosts.push(format!("host.{sample}"));
                wildcard_parents.insert(parent);
            } else {
                let lower = trimmed.to_ascii_lowercase();
                sample_hosts.push(lower.clone());
                sample_hosts.push(format!("zzhost99.{lower}"));
                exact_rules.insert(lower);
            }
        }

        let reference_suffix_len = |host: &str| -> usize {
            let labels: Vec<&str> = host.split('.').collect();
            for i in 0..labels.len() {
                let candidate = labels[i..].join(".");
                if exceptions.contains(&candidate) {
                    return (labels.len() - i).saturating_sub(1);
                }
            }
            for i in 0..labels.len() {
                let candidate = labels[i..].join(".");
                if exact_rules.contains(&candidate) {
                    return labels.len() - i;
                }
                if i + 1 < labels.len() {
                    let parent = labels[i + 1..].join(".");
                    if wildcard_parents.contains(&parent) {
                        return labels.len() - i;
                    }
                }
            }
            1
        };

        let trie = global_trie();
        for host in &sample_hosts {
            let rev: Vec<&str> = host.split('.').rev().collect();
            assert_eq!(
                trie.suffix_label_count(&rev),
                reference_suffix_len(host),
                "PSL suffix_label_count mismatch for {host}"
            );
        }
        // Deep host (> STACK_LABEL_CAP) under a wildcard + exception suffix.
        for host in [
            "a.b.c.d.e.f.g.h.i.j.k.l.m.n.o.p.q.r.s.www.ck",
            "a.b.c.d.e.f.g.h.i.j.k.l.m.n.o.p.q.r.s.zzsample99.ck",
        ] {
            let rev: Vec<&str> = host.split('.').rev().collect();
            assert_eq!(trie.suffix_label_count(&rev), reference_suffix_len(host));
        }
    }
}
