//! Local, zero-telemetry web acquisition and search CLI (`pleb`) and Rust library
//! developed by Memory Sync Hub LLC.
//!
//! The `pleb` CLI binary is the primary user interface; library module APIs follow
//! `0.1.x` SemVer stability.
//!
//! Default builds use the pure-Rust `reqwest` (`rustls`) transport so crates.io
//! installs and offline packaging sandboxes compile without external native binaries.
//! Enabling the optional `cronet` feature activates Chromium 154 Cronet
//! TLS/HTTP2/QUIC fingerprinting when built from a repository checkout containing
//! prebuilt Cronet libraries.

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

#[cfg(unix)]
mod anchored_file;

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
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

pub mod arguments;
pub mod artifacts;
pub mod auth;
pub mod cli;
pub mod context;
pub mod crawl;
pub mod daemon;
pub mod evidence;
pub mod extract;
pub mod fetch;
pub mod log;
pub mod mcp;
pub mod policy;
pub mod schema;
pub mod search;
pub mod setup;
pub mod transport;
