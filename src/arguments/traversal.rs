//! Arguments of the site traversals: CLI `pleb crawl`/`pleb map` and MCP `pleb_crawl`/`pleb_map`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    ByteCount, CrawlDepth, CrawlPageCount, HttpUrl, MapAttempts, MapUrlCount, NonblankString,
    TraversalAttempts,
};
use crate::crawl::{CrawlOptions, MapOptions};
use crate::extract::{ExtractionScope, OutputFormat};
use crate::policy::RobotsPolicy;

/// Traversals honor robots.txt unless told otherwise.
fn respect_robots() -> RobotsPolicy {
    RobotsPolicy::Respect
}

/// Options shared by CLI `pleb crawl` and MCP `pleb_crawl`.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq, Eq)]
pub struct CrawlArguments {
    /// Seed URL.
    #[arg(value_name = "URL")]
    pub url: HttpUrl,
    /// Link depth.
    #[arg(short, long, default_value_t)]
    #[serde(default)]
    pub depth: CrawlDepth,
    /// Page count.
    #[arg(short = 'n', long, default_value_t)]
    #[serde(default)]
    pub max_pages: CrawlPageCount,
    /// Extraction scope.
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    pub scope: ExtractionScope,
    /// Path prefix.
    #[arg(long)]
    #[serde(default)]
    pub path_filter: Option<NonblankString>,
    /// Rank links by query and focus each page.
    #[arg(long)]
    #[serde(default)]
    pub focus: Option<NonblankString>,
    /// Page attempts.
    ///
    /// Counts the seed, failures and skips; defaults to the larger of twice `max_pages` and
    /// `max_pages` plus 4.
    #[arg(long)]
    #[serde(default)]
    pub max_attempts: Option<TraversalAttempts>,
    /// Total body bytes.
    #[arg(long)]
    #[serde(default)]
    pub max_output_bytes: Option<ByteCount>,
    /// Skip the page cache.
    #[arg(long)]
    #[serde(default)]
    pub no_cache: bool,
    /// Fetch document leaves.
    ///
    /// Also fetches discovered PDF, JSON, NDJSON, CSV, TSV and feed documents; otherwise they
    /// are only inventoried.
    #[arg(long)]
    #[serde(default)]
    pub include_leaves: bool,
    /// robots.txt policy.
    ///
    /// `respect` also honors the crawl delay.
    #[arg(long, value_enum, default_value_t = respect_robots())]
    #[serde(default = "respect_robots")]
    pub robots: RobotsPolicy,
}

/// Crawl request with every argument resolved.
#[derive(Clone, Debug)]
pub struct CrawlPlan {
    pub url: String,
    pub options: CrawlOptions,
}

impl CrawlArguments {
    /// Builds the domain request; every constraint is carried by the value types.
    pub fn plan(self) -> CrawlPlan {
        CrawlPlan {
            url: self.url.as_str().to_owned(),
            options: CrawlOptions {
                max_depth: bounded_u32(self.depth.get()),
                max_pages: bounded_u32(self.max_pages.get()),
                format: OutputFormat::Markdown,
                scope: self.scope,
                respect_robots: self.robots.is_respected(),
                path_filter: self.path_filter.map(NonblankString::into_string),
                max_attempts: self
                    .max_attempts
                    .map(|attempts| bounded_u32(attempts.get())),
                max_output_bytes: self.max_output_bytes.map(ByteCount::as_usize),
                focus: self.focus.map(NonblankString::into_string),
                no_cache: self.no_cache,
                include_document_leaves: self.include_leaves,
                ..CrawlOptions::default()
            },
        }
    }
}

/// Options shared by CLI `pleb map` and MCP `pleb_map`.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq, Eq)]
pub struct MapArguments {
    /// Seed URL.
    #[arg(value_name = "URL")]
    pub url: HttpUrl,
    /// URL count.
    #[arg(short = 'n', long, default_value_t)]
    #[serde(default)]
    pub limit: MapUrlCount,
    /// Skip sitemap.xml.
    #[arg(long)]
    #[serde(default)]
    pub no_sitemap: bool,
    /// Path prefix.
    #[arg(long)]
    #[serde(default)]
    pub path_filter: Option<NonblankString>,
    /// Rank destinations by link label and URL path before applying the limit.
    #[arg(long)]
    #[serde(default)]
    pub focus: Option<NonblankString>,
    /// Page attempts.
    #[arg(long, default_value_t)]
    #[serde(default)]
    pub max_attempts: MapAttempts,
    /// Skip the page cache.
    #[arg(long)]
    #[serde(default)]
    pub no_cache: bool,
    /// robots.txt policy.
    #[arg(long, value_enum, default_value_t = respect_robots())]
    #[serde(default = "respect_robots")]
    pub robots: RobotsPolicy,
}

/// Map request with every argument resolved.
#[derive(Clone, Debug)]
pub struct MapPlan {
    pub url: String,
    pub options: MapOptions,
}

impl MapArguments {
    /// Builds the domain request; every constraint is carried by the value types.
    pub fn plan(self) -> MapPlan {
        MapPlan {
            url: self.url.as_str().to_owned(),
            options: MapOptions {
                limit: bounded_u32(self.limit.get()),
                use_sitemap: !self.no_sitemap,
                respect_robots: self.robots.is_respected(),
                path_filter: self.path_filter.map(NonblankString::into_string),
                focus: self.focus.map(NonblankString::into_string),
                max_attempts: bounded_u32(self.max_attempts.get()),
                no_cache: self.no_cache,
                ..MapOptions::default()
            },
        }
    }
}

/// A bounded count whose maximum fits in `u32`.
fn bounded_u32(value: u64) -> u32 {
    u32::try_from(value).expect("traversal bounds fit in u32")
}
