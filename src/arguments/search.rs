//! Arguments of CLI `pleb search` and MCP `pleb_search`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{IsoDate, NonblankString, SearchLimit};
use crate::search::{Freshness, SearchMode, SearchOptions, SearchProvider};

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
    /// Domain filter (comma-separated).
    ///
    /// Restricts results to one or more domains/paths (e.g. `docs.rs,rust-lang.org`).
    #[arg(long)]
    #[serde(default)]
    pub site: Option<NonblankString>,
    /// Exclude domains (comma-separated).
    ///
    /// Drops results from listed domains/paths (e.g. `pinterest.com,quora.com`).
    #[arg(long)]
    #[serde(default)]
    pub exclude_site: Option<NonblankString>,
    /// Minimum publication date (`YYYY-MM-DD`).
    ///
    /// Passed natively to Tavily and Exa, as `after:YYYY-MM-DD` to web engines, and post-filtered on dated results without dropping undated hits.
    #[arg(long, value_name = "YYYY-MM-DD")]
    #[serde(default)]
    pub after: Option<IsoDate>,
    /// Bare URLs only.
    #[arg(long, conflicts_with = "json")]
    #[serde(default)]
    pub urls_only: bool,
    /// Extra snippets.
    ///
    /// Requested from providers that support them.
    #[arg(long)]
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
    #[arg(long)]
    #[serde(default)]
    pub no_cache: bool,
}

/// Search request with every argument resolved.
#[derive(Clone, Debug)]
pub struct SearchPlan {
    pub query: String,
    pub options: SearchOptions,
    /// Print one bare URL per result instead of the result list.
    pub urls_only: bool,
}

impl SearchArguments {
    /// Builds the domain request; every constraint is carried by the value types.
    pub fn plan(self) -> SearchPlan {
        SearchPlan {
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
                read_results: false,
                budget: self.budget,
                no_cache: self.no_cache,
            },
            urls_only: self.urls_only,
        }
    }
}
