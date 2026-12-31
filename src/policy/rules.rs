use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::path::Path;

const BUNDLED_RULES: &str = include_str!("../../data/site-rules.json");
const MAX_SITE_RULES_BYTES: u64 = 256 * 1024;
const SUPPORTED_SITE_RULES_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SiteRule {
    #[serde(default)]
    pub render: Option<String>,
    #[serde(default)]
    pub wait_for_selector: Option<String>,
    #[serde(default)]
    pub rewrite_host: Option<String>,
    #[serde(default)]
    pub accept_markdown: bool,
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Default, Deserialize)]
struct SiteRuleOverlay {
    #[serde(default, deserialize_with = "deserialize_present")]
    render: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    wait_for_selector: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    rewrite_host: Option<Option<String>>,
    #[serde(default)]
    accept_markdown: Option<bool>,
}

impl SiteRuleOverlay {
    fn apply_to(self, rule: &mut SiteRule) {
        if let Some(render) = self.render {
            rule.render = render;
        }
        if let Some(wait_for_selector) = self.wait_for_selector {
            rule.wait_for_selector = wait_for_selector;
        }
        if let Some(rewrite_host) = self.rewrite_host {
            rule.rewrite_host = rewrite_host;
        }
        if let Some(accept_markdown) = self.accept_markdown {
            rule.accept_markdown = accept_markdown;
        }
    }
}

#[derive(Debug, Deserialize)]
struct RuleFileRaw {
    #[serde(default)]
    version: Option<u32>,
    #[serde(default)]
    rules: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct SiteRules {
    rules: HashMap<String, SiteRule>,
}

impl SiteRules {
    /// Constructs an empty rule set without reading any files from disk.
    pub fn empty() -> Self {
        Self {
            rules: HashMap::new(),
        }
    }

    pub fn load(state_dir: &Path) -> Self {
        let overlay_path = state_dir.join("site-rules.json");
        let overlay = read_overlay_checked(&overlay_path);
        Self::from_json_with_overlay(BUNDLED_RULES, overlay.as_deref())
    }

    pub fn from_json_with_overlay(seed: &str, overlay: Option<&str>) -> Self {
        let mut rules = HashMap::new();
        apply_rule_file(&mut rules, seed, "bundled");
        if let Some(ov) = overlay {
            apply_rule_file(&mut rules, ov, "overlay");
        }
        Self { rules }
    }

    pub fn get(&self, host: &str) -> Option<&SiteRule> {
        if let Some(rule) = self.rules.get(host) {
            return Some(rule);
        }
        parent_domain(host)
            .filter(|parent| !crate::net_identity::is_shared_public_suffix(parent))
            .and_then(|parent| self.rules.get(parent))
    }

    pub fn rewrite_url(&self, parsed: &url::Url) -> Option<url::Url> {
        let host = parsed.host_str()?;
        let rule = self.rules.get(host)?;
        let target_host = rule.rewrite_host.as_deref()?;
        if target_host.is_empty() || target_host.eq_ignore_ascii_case(host) {
            return None;
        }
        let mut rewritten = parsed.clone();
        rewritten.set_host(Some(target_host)).ok()?;
        Some(rewritten)
    }
}

fn read_overlay_checked(overlay_path: &Path) -> Option<String> {
    let file = match crate::anchored_file::open_path_without_symlinks(overlay_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            crate::log::warn!(
                "failed to open site-rules overlay {}: {}",
                overlay_path.display(),
                err
            );
            return None;
        }
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => {
            crate::log::warn!(
                "failed to stat site-rules overlay {}: {}",
                overlay_path.display(),
                err
            );
            return None;
        }
    };
    if !meta.is_file() || !crate::anchored_file::owned_by_current_user(&meta) {
        crate::log::warn!(
            "ignoring site-rules overlay {}: must be a regular file owned by current user",
            overlay_path.display()
        );
        return None;
    }
    if meta.len() > MAX_SITE_RULES_BYTES {
        crate::log::warn!(
            "ignoring site-rules overlay {}: exceeds {} byte limit",
            overlay_path.display(),
            MAX_SITE_RULES_BYTES
        );
        return None;
    }
    let bytes =
        match crate::anchored_file::read_at_most(&file, meta.len(), MAX_SITE_RULES_BYTES + 1) {
            Ok(bytes) => bytes,
            Err(err) => {
                crate::log::warn!(
                    "failed to read site-rules overlay {}: {}",
                    overlay_path.display(),
                    err
                );
                return None;
            }
        };
    if bytes.len() as u64 > MAX_SITE_RULES_BYTES {
        crate::log::warn!(
            "ignoring site-rules overlay {}: exceeds {} byte limit",
            overlay_path.display(),
            MAX_SITE_RULES_BYTES
        );
        return None;
    }
    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) => {
            crate::log::warn!(
                "ignoring site-rules overlay {}: invalid UTF-8 ({})",
                overlay_path.display(),
                err
            );
            None
        }
    }
}

fn apply_rule_file(rules: &mut HashMap<String, SiteRule>, data: &str, source: &str) {
    let file = match serde_json::from_str::<RuleFileRaw>(data) {
        Ok(file) => file,
        Err(err) => {
            crate::log::warn!("invalid {} site-rules.json ignored: {}", source, err);
            return;
        }
    };
    if let Some(version) = file.version {
        if version == 0 || version > SUPPORTED_SITE_RULES_VERSION {
            crate::log::warn!(
                "unsupported {} site-rules.json version {} ignored (supported <= {})",
                source,
                version,
                SUPPORTED_SITE_RULES_VERSION
            );
            return;
        }
    }
    for (host, value) in file.rules {
        match serde_json::from_value::<SiteRuleOverlay>(value) {
            Ok(overlay) => {
                let entry = rules.entry(host).or_default();
                overlay.apply_to(entry);
            }
            Err(err) => {
                crate::log::warn!(
                    "invalid {} site-rules.json entry for '{}' ignored: {}",
                    source,
                    host,
                    err
                );
            }
        }
    }
}

pub fn parent_domain(host: &str) -> Option<&str> {
    let dot = host.find('.')?;
    let parent = &host[dot + 1..];
    parent.contains('.').then_some(parent)
}
