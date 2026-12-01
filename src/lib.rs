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
pub mod mcp;
pub mod policy;
pub mod schema;
pub mod search;
pub mod setup;
pub mod transport;
