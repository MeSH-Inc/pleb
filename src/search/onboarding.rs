//! First-run search key onboarding: which providers lack a key, and whether the user already
//! said no, so an installing agent asks once and later sessions do not ask again.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

use crate::auth::CredentialProvider;
use crate::fs_private::{
    acquire_private_lock, ensure_private_dir, open_private_read_optional, write_private_file_atomic,
};

use super::{provider_guide, SearchProviderStatus};

const ONBOARDING_FILE_NAME: &str = "onboarding.json";

const NEXT_STEP: &str = "Ask the user once whether to add search provider keys; DuckDuckGo works without one. Yes: run `pleb auth setup --providers <names> --dialog` (or `pleb auth import-env` if keys are already in the environment) and let the user type each key into the prompt. No: run `pleb auth setup --decline`. Never ask for a key in chat.";

pub const ZERO_KEY_SEARCH_HINT: &str = "No search API keys are configured (only the DuckDuckGo fallback is active, which rate-limits rapid requests). Run `pleb auth setup --dialog` or `pleb auth import-env` to configure a free-tier provider (Brave, Tavily, Exa, or Serper), or inspect `pleb status`.";

/// Returns an actionable onboarding hint when no keyed search providers are configured.
pub fn zero_key_search_hint(state_dir: &Path) -> Option<&'static str> {
    if onboarding_file(state_dir).ok()?.search_keys_declined {
        return None;
    }
    let statuses = super::search_provider_statuses(state_dir).ok()?;
    (search_onboarding(state_dir, &statuses).state == SearchOnboardingState::Pending)
        .then_some(ZERO_KEY_SEARCH_HINT)
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OnboardingFile {
    #[serde(default)]
    search_keys_declined: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchOnboardingState {
    /// No search key is configured and the user has not been asked.
    Pending,
    /// The user declined search keys; do not offer again unless they raise it.
    Declined,
    /// At least one search provider is configured.
    Configured,
    /// The credential store could not be read; `error` says why.
    Unknown,
}

/// A search provider without a credential, with what an agent needs to describe it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct MissingSearchProvider {
    pub provider: &'static str,
    pub role: &'static str,
    pub obtain_label: &'static str,
    pub obtain_url: &'static str,
    pub env_var: &'static str,
}

/// Capability coverage across configured search providers (excluding zero-key DuckDuckGo fallback).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct SearchCapabilityCoverage {
    /// At least one exact/lexical web search provider is configured (Brave, Serper, or SearXNG).
    pub exact: bool,
    /// At least one semantic/neural search provider is configured (Tavily, Exa, or Firecrawl).
    pub semantic: bool,
    /// A self-hosted unmetered provider is configured (SearXNG).
    pub unmetered: bool,
}

/// Search key onboarding standing. `missing` and `next` are present only while `pending`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct SearchOnboarding {
    pub state: SearchOnboardingState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<SearchCapabilityCoverage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<MissingSearchProvider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<&'static str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl SearchOnboarding {
    /// Standing when provider statuses could not be resolved, so callers never omit the field.
    pub fn unknown(error: impl std::fmt::Display) -> Self {
        Self {
            state: SearchOnboardingState::Unknown,
            coverage: None,
            missing: Vec::new(),
            next: None,
            error: Some(format!("{error:#}")),
        }
    }
}

fn onboarding_file(state_dir: &Path) -> Result<OnboardingFile> {
    let Some(file) = open_private_read_optional(&state_dir.join(ONBOARDING_FILE_NAME))? else {
        return Ok(OnboardingFile::default());
    };
    let bytes = crate::anchored_file::read_at_most(&file, file.metadata()?.len(), 16 * 1024)?;
    serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("unrecognized onboarding.json, preserved without changes"))
}

/// Records that the user does not want search keys.
pub fn decline_search_keys(state_dir: &Path) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join("onboarding.lock"))?;
    let mut preferences = onboarding_file(state_dir)?;
    if preferences.search_keys_declined {
        return Ok(());
    }
    preferences.search_keys_declined = true;
    let json = serde_json::to_vec_pretty(&preferences)?;
    write_private_file_atomic(&state_dir.join(ONBOARDING_FILE_NAME), &json)?;
    Ok(())
}

/// Derives the onboarding standing from provider statuses and the decline marker. A configured
/// provider wins over an earlier decline.
pub fn search_onboarding(
    state_dir: &Path,
    statuses: &BTreeMap<String, SearchProviderStatus>,
) -> SearchOnboarding {
    let is_configured = |provider: &CredentialProvider| {
        statuses
            .get(provider.as_str())
            .is_some_and(|status| status.configured)
    };
    let coverage = SearchCapabilityCoverage {
        exact: [
            CredentialProvider::Brave,
            CredentialProvider::Serper,
            CredentialProvider::Searxng,
        ]
        .iter()
        .any(is_configured),
        semantic: [
            CredentialProvider::Tavily,
            CredentialProvider::Exa,
            CredentialProvider::Firecrawl,
            CredentialProvider::Parallel,
        ]
        .iter()
        .any(is_configured),
        unmetered: is_configured(&CredentialProvider::Searxng),
    };
    let state = if CredentialProvider::SEARCH_PROVIDERS
        .iter()
        .any(is_configured)
    {
        SearchOnboardingState::Configured
    } else {
        match onboarding_file(state_dir) {
            Ok(file) if file.search_keys_declined => SearchOnboardingState::Declined,
            Ok(_) => SearchOnboardingState::Pending,
            Err(error) => return SearchOnboarding::unknown(error),
        }
    };
    if state != SearchOnboardingState::Pending {
        return SearchOnboarding {
            state,
            coverage: Some(coverage),
            missing: Vec::new(),
            next: None,
            error: None,
        };
    }
    let missing = CredentialProvider::SEARCH_PROVIDERS
        .iter()
        .filter_map(|&provider| {
            let guide = provider_guide(provider)?;
            Some(MissingSearchProvider {
                provider: provider.as_str(),
                role: guide.role,
                obtain_label: guide.obtain_label,
                obtain_url: guide.obtain_url,
                env_var: provider.env_var(),
            })
        })
        .collect();
    SearchOnboarding {
        state,
        coverage: Some(coverage),
        missing,
        next: Some(NEXT_STEP),
        error: None,
    }
}
