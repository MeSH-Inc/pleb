//! Arguments of CLI `pleb search` and MCP `pleb_search`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ArgumentError, Bounded, IsoDate, NonblankString, Parameter, SearchLimit};
pub use crate::search::SearchReadPlan;
use crate::search::{Freshness, SearchMode, SearchOptions, SearchProvider};

/// Maximum candidate hits fetched in one search-and-read call.
pub const MAX_SEARCH_READ_LIMIT: usize = 10;
/// Bytes read per hit when `outline` or `focus` is given without `read_bytes`.
pub const DEFAULT_SEARCH_READ_BYTES: usize = 2000;

/// Options shared by CLI `pleb search` and MCP `pleb_search`.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq, Eq)]
pub struct SearchArguments {
    /// Search query.
    #[arg(value_name = "QUERY")]
    pub query: NonblankString,
    /// Result count.
    #[arg(short = 'n', long, default_value_t)]
    #[serde(default)]
    pub limit: SearchLimit,
    /// Search provider.
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    pub provider: SearchProvider,
    /// Routing intent.
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    pub mode: SearchMode,
    /// Recency filter.
    #[arg(
        long,
        value_enum,
        long_help = "Recency filter. With --provider auto the filter follows the usual provider order, including the DuckDuckGo fallback. Use --provider to pin a source."
    )]
    #[serde(default)]
    pub freshness: Option<Freshness>,
    /// Domain filter.
    ///
    /// Restricts results to one or more comma-separated domains/paths (e.g. `docs.rs,rust-lang.org`).
    #[arg(long)]
    #[serde(default)]
    pub site: Option<NonblankString>,
    /// Exclude domains.
    ///
    /// Drops results from comma-separated domains/paths (e.g. `pinterest.com,quora.com`).
    #[arg(long, hide_short_help = true)]
    #[serde(default)]
    pub exclude_site: Option<NonblankString>,
    /// Min date (YYYY-MM-DD).
    ///
    /// Passed natively to Tavily and Exa, as `after:YYYY-MM-DD` to web engines, and post-filtered on dated results without dropping undated hits.
    #[arg(long, value_name = "YYYY-MM-DD", hide_short_help = true)]
    #[serde(default)]
    pub after: Option<IsoDate>,
    /// Bare URLs only.
    #[arg(long, conflicts_with = "json")]
    #[serde(default)]
    pub urls_only: bool,
    /// Extra snippets.
    ///
    /// Requested from providers that support them.
    #[arg(long, hide_short_help = true)]
    #[serde(default)]
    pub extra_snippets: bool,
    /// Credit budget policy.
    ///
    /// Applies to `auto` and `federated` routing. Defaults to the policy saved with
    /// `pleb auth budget --policy`, else `balanced`.
    #[arg(
        long,
        value_enum,
        help = "Credit budget policy",
        long_help = "Credit budget policy for --provider auto and federated. balanced skips providers with no credits left and tries over-pace, one-time, or paid credit pools last; free-only uses only SearXNG, DuckDuckGo, and free allowances with known remaining credits; ignore keeps the fixed provider order. Defaults to the policy saved with `pleb auth budget --policy`, which MCP pleb_search also follows, else balanced."
    )]
    #[serde(default)]
    pub budget: Option<crate::search::BudgetPolicy>,
    /// Skip the search cache.
    #[arg(long, hide_short_help = true)]
    #[serde(default)]
    pub no_cache: bool,
    /// Bytes per hit (e.g. 2000).
    ///
    /// Public pages only. Up to ten hits. In MCP, requires structured protocol (2025-06-18+).
    #[arg(long, value_name = "BYTES")]
    #[serde(default)]
    pub read_bytes: Option<Bounded<1, 12000>>,
    /// Read focus topic.
    ///
    /// Reads the passages of the top hits about this topic, 2,000 bytes per hit without
    /// `read_bytes`. Overrides the operator-stripped default focus derived from `query`.
    #[arg(long, value_name = "TOPIC", hide_short_help = true)]
    #[serde(default)]
    pub focus: Option<NonblankString>,
    /// Read hit outlines (2000 B).
    ///
    /// Fetches top public hits and returns their outlines for SHA-256-pinned section reads.
    #[arg(long)]
    #[serde(default)]
    pub outline: bool,
    /// Omit links when reading.
    #[arg(long, hide_short_help = true)]
    #[serde(default)]
    pub no_links: bool,
}

/// Search request with every argument resolved.
#[derive(Clone, Debug)]
pub struct SearchPlan {
    pub query: String,
    pub options: SearchOptions,
    /// Print one bare URL per result instead of the result list.
    pub urls_only: bool,
    /// When set, fetch and project the top public search hits in one round trip.
    pub read: Option<SearchReadPlan>,
}

impl SearchArguments {
    /// Validates cross-field search-and-read rules and builds the resolved plan.
    pub fn validate(self) -> Result<SearchPlan, ArgumentError> {
        let reading = self.read_bytes.is_some() || self.outline || self.focus.is_some();
        if self.outline && self.focus.is_some() {
            return Err(ArgumentError::rule(
                "{0} cannot be combined with {1}",
                [Parameter::named("outline"), Parameter::named("focus")],
            ));
        }
        if !reading && self.no_links {
            return Err(ArgumentError::rule(
                "{0} requires {1}, {2} or {3}",
                [
                    Parameter::named("no_links"),
                    Parameter::named("read_bytes"),
                    Parameter::named("focus"),
                    Parameter::named("outline"),
                ],
            ));
        }
        if reading {
            let requested_by = if self.read_bytes.is_some() {
                "read_bytes"
            } else if self.outline {
                "outline"
            } else {
                "focus"
            };
            if self.urls_only {
                return Err(ArgumentError::rule(
                    "{0} cannot be combined with {1}",
                    [
                        Parameter::named(requested_by),
                        Parameter::named("urls_only"),
                    ],
                ));
            }
            if self.limit.as_usize() > MAX_SEARCH_READ_LIMIT {
                return Err(ArgumentError::rule(
                    "{0} reads at most 10 hits; set {1} to 10 or less",
                    [Parameter::named(requested_by), Parameter::named("limit")],
                ));
            }
        }
        let read = reading.then(|| SearchReadPlan {
            max_bytes: self
                .read_bytes
                .map(Bounded::as_usize)
                .unwrap_or(DEFAULT_SEARCH_READ_BYTES),
            focus: self.focus.map(NonblankString::into_string),
            outline: self.outline,
            no_links: self.no_links,
        });
        Ok(SearchPlan {
            query: self.query.into_string(),
            options: SearchOptions {
                limit: self.limit,
                provider: self.provider,
                mode: self.mode,
                freshness: self.freshness,
                site: self.site.map(NonblankString::into_string),
                exclude_site: self.exclude_site.map(NonblankString::into_string),
                after: self.after.map(IsoDate::into_string),
                extra_snippets: self.extra_snippets,
                read_results: reading,
                budget: self.budget,
                no_cache: self.no_cache,
                no_site_index: false,
            },
            urls_only: self.urls_only,
            read,
        })
    }
}
