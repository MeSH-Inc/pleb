//! Credential bundle: selected credentials packed into the single `PLEB_CREDENTIALS`
//! environment value, so a sandbox or cloud environment needs one secret instead of one per
//! provider.
//!
//! Wire format: `pleb-credentials-v1:` followed by unpadded base64url of a JSON object that maps
//! credential slots (`brave`, `web-bot-auth-jwk`, ...) to their values.

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::Serialize;
use std::collections::BTreeMap;

use super::{CredentialProvider, SecretString, ZeroizingBytes, ZeroizingCredentialMap};

/// Environment variable carrying a credential bundle.
pub const BUNDLE_ENV: &str = "PLEB_CREDENTIALS";
const BUNDLE_PREFIX: &str = "pleb-credentials-v1:";
/// Each validated, printable ASCII byte can expand to two JSON bytes.
/// Charge quotes, colon and separator per slot, plus braces and unpadded
/// base64url. The same bound governs export and import.
const MAX_BUNDLE_BYTES: usize = {
    let mut json_bytes = 2;
    let mut i = 0;
    while i < CredentialProvider::ALL.len() {
        json_bytes += CredentialProvider::ALL[i].as_str().len() + 6 + 2 * super::MAX_SECRET_BYTES;
        i += 1;
    }
    BUNDLE_PREFIX.len() + (json_bytes * 4).div_ceil(3)
};

/// Credential groups selectable for export. Search keys are the default; the Web Bot Auth
/// signing key and Cloudflare Access service token grant identity and must be requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialGroup {
    Search,
    WebBotAuth,
    CdpAccess,
}

impl CredentialGroup {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::WebBotAuth => "web-bot-auth",
            Self::CdpAccess => "cdp-access",
        }
    }

    pub const fn providers(self) -> &'static [CredentialProvider] {
        match self {
            Self::Search => CredentialProvider::SEARCH_PROVIDERS,
            Self::WebBotAuth => &[
                CredentialProvider::WebBotAuthJwk,
                CredentialProvider::WebBotAuthAgent,
            ],
            Self::CdpAccess => &[
                CredentialProvider::CdpAccessClientId,
                CredentialProvider::CdpAccessClientSecret,
                CredentialProvider::CdpAccessHost,
            ],
        }
    }
}

/// Encodes validated credentials into one bundle value.
pub(super) fn encode_bundle(
    credentials: &[(CredentialProvider, &SecretString)],
) -> Result<SecretString> {
    if credentials
        .iter()
        .any(|(_, s)| s.as_str().len() > super::MAX_SECRET_BYTES)
    {
        bail!("credential exceeds export limit");
    }
    let map: BTreeMap<&str, &str> = credentials
        .iter()
        .map(|(provider, secret)| (provider.as_str(), secret.as_str()))
        .collect();
    let json =
        ZeroizingBytes::new(serde_json::to_vec(&map).expect("string map serializes to JSON"));
    let mut encoded =
        String::with_capacity(BUNDLE_PREFIX.len() + json.as_slice().len() * 4 / 3 + 4);
    encoded.push_str(BUNDLE_PREFIX);
    URL_SAFE_NO_PAD.encode_string(json.as_slice(), &mut encoded);
    let encoded = SecretString::new(encoded);
    if encoded.as_str().len() > MAX_BUNDLE_BYTES {
        bail!("{BUNDLE_ENV} exceeds {MAX_BUNDLE_BYTES} bytes");
    }
    Ok(encoded)
}

/// Decodes a bundle into a slot-keyed map. Slot names are checked here; values are validated by
/// the resolver for the providers it resolves.
pub(super) fn decode_bundle(raw: &str) -> Result<ZeroizingCredentialMap> {
    let trimmed = raw.trim_matches([' ', '\t', '\r', '\n']);
    if trimmed.len() > MAX_BUNDLE_BYTES {
        bail!("{BUNDLE_ENV} exceeds {MAX_BUNDLE_BYTES} bytes");
    }
    let Some(payload) = trimmed.strip_prefix(BUNDLE_PREFIX) else {
        bail!(
            "{BUNDLE_ENV} must start with `{BUNDLE_PREFIX}` (produce it with `pleb auth export`)"
        );
    };
    let json = ZeroizingBytes::new(
        URL_SAFE_NO_PAD
            .decode(payload)
            .ok()
            .with_context(|| format!("{BUNDLE_ENV} payload is not unpadded base64url"))?,
    );
    let map = ZeroizingCredentialMap(
        serde_json::from_slice::<BTreeMap<String, String>>(json.as_slice())
            .ok()
            .with_context(|| {
                format!("{BUNDLE_ENV} payload is not a JSON object of string values")
            })?,
    );
    for slot in map.0.keys() {
        if !CredentialProvider::ALL
            .iter()
            .any(|provider| provider.as_str() == slot)
        {
            bail!("{BUNDLE_ENV} names unknown credential slot `{slot}`");
        }
    }
    Ok(map)
}

/// Reads and decodes `PLEB_CREDENTIALS`; unset or blank means no bundle.
pub(super) fn bundle_from_env() -> Result<Option<ZeroizingCredentialMap>> {
    let Ok(raw) = std::env::var(BUNDLE_ENV) else {
        return Ok(None);
    };
    let raw = SecretString::new(raw);
    if raw.as_str().trim().is_empty() {
        return Ok(None);
    }
    decode_bundle(raw.as_str()).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_maximum_credentials_fit_the_same_export_and_import_bound() {
        use CredentialProvider::*;
        let escaped = "\\".repeat(super::super::MAX_SECRET_BYTES);
        let credentials: Vec<_> = [Brave, Tavily, Serper, Exa, Firecrawl, CdpAccessClientId]
            .into_iter()
            .map(|p| (p, super::super::validate_credential(p, &escaped).unwrap()))
            .collect();
        let refs: Vec<_> = credentials.iter().map(|(p, s)| (*p, s)).collect();
        let encoded = encode_bundle(&refs).unwrap();
        assert_eq!(encoded.as_str().len(), 65_671);
        let decoded = decode_bundle(encoded.as_str()).unwrap();
        assert_eq!(decoded.0.len(), refs.len());
        for (provider, _) in &refs {
            assert_eq!(decoded.0[provider.as_str()], escaped);
        }
        let oversize = SecretString::new(format!("{escaped}a"));
        assert!(encode_bundle(&[(Brave, &oversize)]).is_err());
        assert!(decode_bundle(&"a".repeat(MAX_BUNDLE_BYTES + 1)).is_err());
    }

    #[test]
    fn bundle_round_trips_and_rejects_malformed_values() {
        let brave = SecretString::new("brave-secret");
        let searxng = SecretString::new("http://127.0.0.1:8888");
        let bundle = encode_bundle(&[
            (CredentialProvider::Brave, &brave),
            (CredentialProvider::Searxng, &searxng),
        ])
        .unwrap();
        assert!(bundle.as_str().starts_with(BUNDLE_PREFIX));
        assert!(!bundle.as_str().contains("brave-secret"));

        let decoded = decode_bundle(&format!(" {}\n", bundle.as_str())).unwrap();
        assert_eq!(decoded.0["brave"], "brave-secret");
        assert_eq!(decoded.0["searxng"], "http://127.0.0.1:8888");
        assert_eq!(decoded.0.len(), 2);

        let missing_prefix = decode_bundle("eyJicmF2ZSI6IngifQ").unwrap_err();
        assert!(missing_prefix.to_string().contains("must start with"));

        let not_base64 = decode_bundle("pleb-credentials-v1:***").unwrap_err();
        assert!(not_base64.to_string().contains("base64url"));

        let unknown = URL_SAFE_NO_PAD.encode(br#"{"bing":"key"}"#);
        let unknown = decode_bundle(&format!("{BUNDLE_PREFIX}{unknown}")).unwrap_err();
        assert!(unknown
            .to_string()
            .contains("unknown credential slot `bing`"));

        let non_string = URL_SAFE_NO_PAD.encode(br#"{"brave":7}"#);
        let non_string = decode_bundle(&format!("{BUNDLE_PREFIX}{non_string}")).unwrap_err();
        assert!(non_string
            .to_string()
            .contains("JSON object of string values"));
        assert!(!non_string.to_string().contains('7'));
    }
}
