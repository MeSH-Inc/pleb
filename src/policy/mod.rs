pub mod cache;
pub mod page_cache;
pub mod robots;
pub mod rules;
pub mod source;

pub use crate::net_identity::public_suffix;
pub use cache::{SiteCache, SiteCacheEntry};
pub use page_cache::{
    clear_docs_index_cache, docs_index_cache_stats, DiskCacheProfile, DocsIndexHintRecord,
    PageCache, PageCacheKey, PageCacheLookup, PageCacheStats, PageCacheStoreInput,
    DOCS_INDEX_CACHE_PROFILE, PAGE_CACHE_PROFILE,
};
pub use rules::{parent_domain, SiteRule, SiteRules};
pub use source::{
    compute_safe_referer, exclude_site_constraints, in_any_read_scope, in_read_scope,
    is_local_or_private_host, is_local_or_private_ip, is_loopback_host, is_markdown_content_type,
    is_mirror_acceptable_content_type, is_safe_alternate_url, is_safe_redirect_url,
    is_safe_subresource_url, normalize_site, normalize_sites, parse_markdown_link_header,
    read_destination, resolve_feed_rewrite, resolve_raw_source_candidate,
    resolve_spa_api_escalation, result_matches_any_site, result_matches_site, site_constraints,
    FeedRewriteCandidate, RawSourceCandidate, RawSourceKind, SpaApiCandidate, SpaApiKind,
};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum BlockReason {
    CloudflareChallenge,
    BotChallenge,
    EdgeWafBlock,
    OriginForbidden,
    LoginWall,
    CookieWall,
    RateLimited,
}

impl BlockReason {
    pub(crate) fn allows_browser_fallback(self) -> bool {
        matches!(self, Self::EdgeWafBlock | Self::OriginForbidden)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CloudflareChallenge => "cloudflare_challenge",
            Self::BotChallenge => "bot_challenge",
            Self::EdgeWafBlock => "edge_waf_block",
            Self::OriginForbidden => "origin_forbidden",
            Self::LoginWall => "login_wall",
            Self::CookieWall => "cookie_wall",
            Self::RateLimited => "rate_limited",
        }
    }
}

impl std::fmt::Display for BlockReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn parse_retry_after_secs(raw: Option<&str>) -> Option<u64> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

/// Machine-readable completeness classification of acquired document content.
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ContentOutcome {
    /// Acquired document passed response classification with usable content.
    Complete,
    /// Response remained an unhydrated JavaScript shell (unrendered or after rendering).
    IncompleteShell,
    /// Document (e.g., scanned PDF) contains only image/non-text content with zero extractable text.
    ImageOnlyDocument,
}

impl ContentOutcome {
    /// Returns the canonical snake_case string name for this outcome.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::IncompleteShell => "incomplete_shell",
            Self::ImageOnlyDocument => "image_only_document",
        }
    }
}

/// Linked resource indexing and enrichment policy.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ResourcePolicy {
    #[default]
    None,
    Manifest,
    Transcripts,
    Diagrams,
    All,
}

/// Resource descriptor listing of offline extraction, which cannot fetch resources.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ResourceListing {
    #[default]
    None,
    Manifest,
}

/// Transport used to acquire a page.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RenderMode {
    #[default]
    Auto,
    Cef,
    Cdp,
    Cronet,
}

/// Representation selection: `literal` fetches the requested URL as given, without host
/// rewrites, forge raw-source rewrites, or structured source negotiation.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SourceMode {
    #[default]
    Auto,
    Negotiate,
    Literal,
}

/// Whether acquisition honors `robots.txt`; the default differs per operation.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RobotsPolicy {
    Respect,
    Ignore,
}

impl RobotsPolicy {
    pub fn is_respected(self) -> bool {
        self == Self::Respect
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryTransport {
    Cronet,
    Cef,
    Cdp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationBackend {
    None,
    Cef,
    Cdp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrategyPlan {
    pub primary: PrimaryTransport,
    pub escalation: EscalationBackend,
    pub allow_cronet_fallback: bool,
}

impl SiteCacheEntry {
    /// Learned CEF hints yield to Markdown discovery. Explicit render policy
    /// and site rules retain precedence in plan_strategy.
    pub(crate) fn applies_to_source(
        &self,
        source: SourceMode,
        accept_markdown: bool,
        no_cache: bool,
        lookup: Option<&PageCacheLookup>,
        html_key: &str,
    ) -> bool {
        let needs_discovery = no_cache
            || self.cef_required_for.as_deref() != Some(html_key)
            || matches!(lookup,
                Some(PageCacheLookup::Fresh(entry) | PageCacheLookup::Stale(entry))
                    if entry.is_mirror_representation() || !entry.markdown_discovery_checked
            );
        self.strategy != "cef"
            || !(accept_markdown || (source == SourceMode::Auto && needs_discovery))
    }
}

pub fn plan_strategy(
    render_mode: RenderMode,
    rule: Option<&SiteRule>,
    cached: Option<&SiteCacheEntry>,
    cef_available: bool,
    cdp_available: bool,
    prefer_cdp: bool,
) -> StrategyPlan {
    let default_escalation = if prefer_cdp && cdp_available {
        EscalationBackend::Cdp
    } else if cef_available {
        EscalationBackend::Cef
    } else if cdp_available {
        EscalationBackend::Cdp
    } else {
        EscalationBackend::None
    };

    let fallback = |escalation| StrategyPlan {
        primary: PrimaryTransport::Cronet,
        escalation,
        allow_cronet_fallback: false,
    };

    match render_mode {
        RenderMode::Cronet => fallback(EscalationBackend::None),
        RenderMode::Cef => StrategyPlan {
            primary: PrimaryTransport::Cef,
            escalation: EscalationBackend::None,
            allow_cronet_fallback: false,
        },
        RenderMode::Cdp => StrategyPlan {
            primary: PrimaryTransport::Cdp,
            escalation: EscalationBackend::None,
            allow_cronet_fallback: false,
        },
        RenderMode::Auto => {
            let preferred = match rule.and_then(|r| r.render.as_deref()) {
                known @ Some("cdp" | "cef" | "cronet") => known,
                _ => cached.map(|c| c.strategy.as_str()),
            };
            let browser = |primary| StrategyPlan {
                primary,
                escalation: EscalationBackend::None,
                allow_cronet_fallback: true,
            };
            match preferred {
                Some("cdp") if cdp_available => browser(PrimaryTransport::Cdp),
                Some("cef") if prefer_cdp && cdp_available => browser(PrimaryTransport::Cdp),
                Some("cef") if cef_available => browser(PrimaryTransport::Cef),
                _ => fallback(default_escalation),
            }
        }
    }
}
