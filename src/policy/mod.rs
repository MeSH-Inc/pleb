pub mod cache;
pub mod classify;
pub mod page_cache;
pub mod public_suffix;
pub mod robots;
pub mod rules;
pub mod source;

pub use cache::{SiteCache, SiteCacheEntry};
pub use classify::{
    classify_response, classify_response_with_context, classify_response_with_headers,
    classify_response_with_parsed, detect_challenge, detect_interstitial_challenge,
    detect_js_shell, parse_retry_after_secs, BlockReason, ResponseClassification,
};
pub use page_cache::{
    PageCache, PageCacheKey, PageCacheLookup, PageCacheStats, PageCacheStoreInput,
};
pub use rules::{parent_domain, SiteRule, SiteRules};
pub use source::{
    compute_safe_referer, is_local_or_private_host, is_local_or_private_ip, is_loopback_host,
    is_markdown_content_type, is_mirror_acceptable_content_type, is_safe_alternate_url,
    is_safe_redirect_url, is_safe_subresource_url, parse_markdown_link_header,
    resolve_feed_rewrite, resolve_raw_source_candidate, FeedRewriteCandidate, RawSourceCandidate,
    RawSourceKind,
};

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

/// WebMCP tool indexing policy.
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
pub enum ToolPolicy {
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

    match render_mode {
        RenderMode::Cronet => StrategyPlan {
            primary: PrimaryTransport::Cronet,
            escalation: EscalationBackend::None,
            allow_cronet_fallback: false,
        },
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
            let rule_render = rule.and_then(|r| r.render.as_deref());
            match rule_render {
                Some("cdp") => {
                    if cdp_available {
                        StrategyPlan {
                            primary: PrimaryTransport::Cdp,
                            escalation: EscalationBackend::None,
                            allow_cronet_fallback: true,
                        }
                    } else {
                        StrategyPlan {
                            primary: PrimaryTransport::Cronet,
                            escalation: default_escalation,
                            allow_cronet_fallback: false,
                        }
                    }
                }
                Some("cef") => {
                    if prefer_cdp && cdp_available {
                        StrategyPlan {
                            primary: PrimaryTransport::Cdp,
                            escalation: EscalationBackend::None,
                            allow_cronet_fallback: true,
                        }
                    } else if cef_available {
                        StrategyPlan {
                            primary: PrimaryTransport::Cef,
                            escalation: EscalationBackend::None,
                            allow_cronet_fallback: true,
                        }
                    } else {
                        StrategyPlan {
                            primary: PrimaryTransport::Cronet,
                            escalation: default_escalation,
                            allow_cronet_fallback: false,
                        }
                    }
                }
                Some("cronet") => StrategyPlan {
                    primary: PrimaryTransport::Cronet,
                    escalation: default_escalation,
                    allow_cronet_fallback: false,
                },
                _ => match cached.map(|c| c.strategy.as_str()) {
                    Some("cdp") if cdp_available => StrategyPlan {
                        primary: PrimaryTransport::Cdp,
                        escalation: EscalationBackend::None,
                        allow_cronet_fallback: true,
                    },
                    Some("cef") if prefer_cdp && cdp_available => StrategyPlan {
                        primary: PrimaryTransport::Cdp,
                        escalation: EscalationBackend::None,
                        allow_cronet_fallback: true,
                    },
                    Some("cef") if cef_available => StrategyPlan {
                        primary: PrimaryTransport::Cef,
                        escalation: EscalationBackend::None,
                        allow_cronet_fallback: true,
                    },
                    _ => StrategyPlan {
                        primary: PrimaryTransport::Cronet,
                        escalation: default_escalation,
                        allow_cronet_fallback: false,
                    },
                },
            }
        }
    }
}
