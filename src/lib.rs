//! Local, zero-telemetry web acquisition, extraction, search, MCP server, and
//! verifiable local evidence CLI (`pleb`) developed by Memory Sync Hub LLC.
//!
//! # Binary-Only Stability Policy
//!
//! **`pleb` follows binary-first Semantic Versioning.** The `1.0` compatibility
//! contract covers the `pleb` CLI binary, exit codes, `pleb schema` Draft 2020-12
//! contracts, `pleb mcp` server, `cite:` URI grammar, and durable `<state_dir>`
//! formats (see `STABILITY.md` and `SECURITY.md`).
//!
//! This `[lib]` target exists strictly as private internal plumbing for the
//! `pleb` binary, benchmarks, and integration test suite. All modules below are
//! `#[doc(hidden)]`, unsupported for external Rust crate embedding, and excluded
//! from SemVer stability guarantees.
//!
//! Default builds use the owned pure-Rust async HTTP/1.1 (`rustls`) transport so
//! `crates.io` installs and offline packaging sandboxes compile without external
//! native binaries. Enabling `--features cronet` activates Chromium Cronet
//! TLS/HTTP2/QUIC fingerprinting when built with the prebuilt Cronet library.

// Generate the public error vocabulary from the same patterns used at runtime.
macro_rules! error_kinds {
    ($($pattern:pat => $kind:literal,)* $(@forward $fallback:pat => $forward:expr)?) => {
        pub(crate) const ERROR_KINDS: &'static [&'static str] = &[$($kind),*];

        pub fn kind(&self) -> &'static str {
            match self {
                $($pattern => $kind,)*
                $($fallback => $forward,)?
            }
        }
    };
}

#[cfg(not(unix))]
compile_error!("pleb requires a Unix target (macOS or Linux)");

mod anchored_file;
mod work;

#[cfg(test)]
#[path = "../tests/common/state_dir.rs"]
pub(crate) mod test_state;

pub(crate) fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

pub(crate) const FNV1A_64_OFFSET_BASIS: u64 = 0xcbf29ce484222325;

pub(crate) fn fnv1a_64_extend(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub(crate) fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    let Some(last_start) = haystack.len().checked_sub(needle.len()) else {
        return false;
    };
    // Search for the byte least common in HTML, then confirm the whole needle.
    let (offset, &rare) = needle
        .iter()
        .enumerate()
        .min_by_key(|(_, byte)| {
            b" etaoinsrlcdph</=\"->um.gfbwyv"
                .iter()
                .position(|common| *common == byte.to_ascii_lowercase())
                .map_or(0, |rank| 64 - rank)
        })
        .expect("needle is not empty");
    let window = &haystack[offset..=offset + last_start];
    memchr::memchr2_iter(rare.to_ascii_lowercase(), rare.to_ascii_uppercase(), window)
        .any(|start| haystack[start..start + needle.len()].eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod contains_equivalence {
    #[test]
    fn memchr_search_matches_window_search() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let alphabet = b"aAbBqQ-<@`[{\0\xff\xe1\xc1k ";
        let mut hits = 0;
        for _ in 0..400_000 {
            let width = 2 + next(alphabet.len() - 1);
            let hay: Vec<u8> = (0..next(24)).map(|_| alphabet[next(width)]).collect();
            let needle: Vec<u8> = (0..next(5)).map(|_| alphabet[next(width)]).collect();
            let old = needle.is_empty()
                || hay
                    .windows(needle.len())
                    .any(|w| w.eq_ignore_ascii_case(&needle));
            hits += usize::from(old);
            assert_eq!(
                super::contains_ascii_ci(&hay, &needle),
                old,
                "{hay:?} {needle:?}"
            );
        }
        assert!(hits > 40_000 && hits < 390_000, "{hits}");
    }
}

/// Compute lowercase SHA-256 hex digest over exact acquired source bytes.
#[doc(hidden)]
pub fn sha256_hex(bytes: &[u8]) -> String {
    sha256_digest_hex(ring::digest::digest(&ring::digest::SHA256, bytes))
}

pub(crate) fn sha256_digest_hex(digest: ring::digest::Digest) -> String {
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[doc(hidden)]
pub mod arguments;
#[doc(hidden)]
pub mod artifacts;
#[doc(hidden)]
pub mod auth;
#[doc(hidden)]
pub mod calendar;
#[doc(hidden)]
pub mod classify;
#[doc(hidden)]
pub mod cli;
#[doc(hidden)]
pub mod context;
#[doc(hidden)]
pub mod crawl;
#[doc(hidden)]
pub mod daemon;
#[doc(hidden)]
pub mod evidence;
#[doc(hidden)]
pub mod extract;
#[doc(hidden)]
pub mod fetch;
#[doc(hidden)]
pub mod fs_private;
#[doc(hidden)]
pub mod history;
#[doc(hidden)]
pub mod http_evidence;
#[doc(hidden)]
pub mod log;
#[doc(hidden)]
pub mod mcp;
#[doc(hidden)]
pub mod net_identity;
#[doc(hidden)]
pub mod policy;
pub(crate) mod politeness;
#[doc(hidden)]
pub mod reference;
#[doc(hidden)]
pub mod runtime;
#[doc(hidden)]
pub mod schema;
#[doc(hidden)]
pub mod search;
#[doc(hidden)]
pub mod setup;
#[doc(hidden)]
pub mod stats;
#[doc(hidden)]
pub mod surface;
#[doc(hidden)]
pub mod transport;
pub(crate) mod usage;
