use crate::policy::page_cache::{classify_hop_evidence_refusal, PublicCaptureRefusal};
use anyhow::Result;
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine as _,
};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::Ed25519KeyPair;
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

use super::{
    HttpCacheEvidence, HttpResponse, RequestHeaderOptions, TransportClient, TransportError,
    TransportErrorKind, WebBotAuthHeaders,
};
use crate::auth::{CredentialProvider, SecretString};

pub const SIGNATURE_TTL_SECS: u64 = 300;
pub const REFRESH_SKEW_SECS: u64 = 30;
pub const MAX_CACHED_AUTHORITIES: usize = 256;
pub const MAX_SIGNED_REDIRECT_HOPS: usize = 10;

pub fn ed25519_jwk_thumbprint(x_bytes: &[u8; 32]) -> String {
    let x_b64 = URL_SAFE_NO_PAD.encode(x_bytes);
    let canonical = format!(r#"{{"crv":"Ed25519","kty":"OKP","x":"{x_b64}"}}"#);
    let digest = ring::digest::digest(&ring::digest::SHA256, canonical.as_bytes());
    URL_SAFE_NO_PAD.encode(digest.as_ref())
}

#[derive(Default)]
struct SignatureCache {
    entries: HashMap<String, CachedSignature>,
    next_seq: u64,
}

pub struct WebBotAuthSigner {
    key_id: String,
    signature_agent: String,
    keypair: Arc<Ed25519KeyPair>,
    rng: SystemRandom,
    cache: Mutex<SignatureCache>,
    allow_loopback_for_test: bool,
}

struct CachedSignature {
    created: u64,
    expires: u64,
    seq: u64,
    headers: WebBotAuthHeaders,
}

impl fmt::Debug for WebBotAuthSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebBotAuthSigner")
            .field("key_id", &self.key_id)
            .field("signature_agent", &self.signature_agent)
            .field("allow_loopback_for_test", &self.allow_loopback_for_test)
            .finish_non_exhaustive()
    }
}

impl WebBotAuthSigner {
    pub fn from_state_dir(state_dir: &Path) -> Result<Option<Self>> {
        let mut resolved = crate::auth::resolve_credentials(
            state_dir,
            &[
                CredentialProvider::WebBotAuthJwk,
                CredentialProvider::WebBotAuthAgent,
            ],
        )?;
        let jwk = resolved.remove(&CredentialProvider::WebBotAuthJwk);
        let agent = resolved.remove(&CredentialProvider::WebBotAuthAgent);
        match (jwk, agent) {
            (None, None) => Ok(None),
            (Some(j), Some(a)) => Self::from_credentials(&j.value, &a.value).map(Some),
            (Some(_), None) => anyhow::bail!(
                "incomplete Web Bot Auth configuration: run `pleb auth set web-bot-auth-agent`"
            ),
            (None, Some(_)) => anyhow::bail!(
                "incomplete Web Bot Auth configuration: run `pleb auth set web-bot-auth-jwk`"
            ),
        }
    }

    pub fn from_credentials(jwk: &SecretString, agent: &SecretString) -> Result<Self> {
        let parsed_jwk = crate::auth::parse_ed25519_jwk(jwk.as_str())?;
        let validated_agent =
            crate::auth::validate_credential(CredentialProvider::WebBotAuthAgent, agent.as_str())?;
        Ok(Self {
            key_id: parsed_jwk.key_id,
            signature_agent: validated_agent.as_str().to_string(),
            keypair: Arc::new(parsed_jwk.keypair),
            rng: SystemRandom::new(),
            cache: Mutex::new(SignatureCache::default()),
            allow_loopback_for_test: false,
        })
    }

    pub fn with_allow_loopback_for_test(mut self, allow: bool) -> Self {
        self.allow_loopback_for_test = allow;
        self
    }

    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    pub fn signature_agent(&self) -> &str {
        &self.signature_agent
    }

    pub fn is_url_eligible(&self, url: &Url) -> bool {
        if url.scheme() != "https" {
            return false;
        }
        let Some(host) = url.host_str() else {
            return false;
        };
        if self.allow_loopback_for_test && crate::policy::is_loopback_host(host) {
            return true;
        }
        !crate::policy::is_local_or_private_host(host)
    }

    pub fn sign_url(&self, url: &Url) -> Result<Option<WebBotAuthHeaders>> {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| anyhow::anyhow!("system clock is before UNIX epoch"))?
            .as_secs();
        self.sign_url_at(url, now_secs)
    }

    pub fn sign_url_at(&self, url: &Url, now_secs: u64) -> Result<Option<WebBotAuthHeaders>> {
        if !self.is_url_eligible(url) {
            return Ok(None);
        }
        let Some(authority) = format_authority(url) else {
            return Ok(None);
        };

        let mut guard = self
            .cache
            .lock()
            .map_err(|_| anyhow::anyhow!("Web Bot Auth signature cache lock poisoned"))?;

        if let Some(cached) = guard.entries.get(&authority) {
            if now_secs >= cached.created
                && now_secs < cached.expires.saturating_sub(REFRESH_SKEW_SECS)
            {
                return Ok(Some(cached.headers.clone()));
            }
        }

        let mut nonce_bytes = [0u8; 32];
        self.rng
            .fill(&mut nonce_bytes)
            .map_err(|_| anyhow::anyhow!("failed to generate Web Bot Auth nonce"))?;
        let nonce = URL_SAFE_NO_PAD.encode(nonce_bytes);

        let created = now_secs;
        let expires = now_secs.saturating_add(SIGNATURE_TTL_SECS);
        let signature_agent_sf = format!("\"{}\"", self.signature_agent);
        let sig_params = format!(
            "(\"@authority\" \"signature-agent\");created={created};expires={expires};keyid=\"{}\";nonce=\"{nonce}\";alg=\"ed25519\";tag=\"web-bot-auth\"",
            self.key_id
        );
        let signature_base = format!(
            "\"@authority\": {authority}\n\"signature-agent\": {signature_agent_sf}\n\"@signature-params\": {sig_params}"
        );
        let sig = self.keypair.sign(signature_base.as_bytes());
        let headers = WebBotAuthHeaders {
            signature: format!("sig1=:{}:", STANDARD.encode(sig.as_ref())),
            signature_input: format!("sig1={sig_params}"),
            signature_agent: signature_agent_sf,
        };

        if !guard.entries.contains_key(&authority) && guard.entries.len() >= MAX_CACHED_AUTHORITIES
        {
            if let Some(evict_key) = guard
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(k, _)| k.clone())
            {
                guard.entries.remove(&evict_key);
            }
        }

        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.wrapping_add(1);
        guard.entries.insert(
            authority,
            CachedSignature {
                created,
                expires,
                seq,
                headers: headers.clone(),
            },
        );

        Ok(Some(headers))
    }
}

fn format_authority(url: &Url) -> Option<String> {
    let host = crate::policy::source::canonical_url_host(url).filter(|h| !h.is_empty())?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

fn safe_hop_referer(referer: Option<&str>, next_url: &Url) -> Option<String> {
    let raw = referer?;
    if let Ok(parsed) = Url::parse(raw) {
        if parsed.scheme() == "https" && next_url.scheme() != "https" {
            return None;
        }
    }
    Some(raw.to_string())
}

fn resolve_hop_redirect(
    resp: &HttpResponse,
    origin_url: &Url,
    current_url: &Url,
    hop: usize,
    forbid_downgrade_and_userinfo: bool,
) -> Result<Option<Url>> {
    if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let Some(raw_loc) = resp
        .location_header
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let next_url = current_url.join(raw_loc).map_err(|_| {
        anyhow::Error::new(TransportError::new(
            TransportErrorKind::RedirectBlocked,
            "blocked malformed redirect location",
        ))
    })?;
    if forbid_downgrade_and_userinfo {
        if !next_url.username().is_empty() || next_url.password().is_some() {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                "blocked redirect containing URL userinfo",
            )));
        }
        if (origin_url.scheme() == "https" || current_url.scheme() == "https")
            && next_url.scheme() != "https"
        {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                "blocked https-to-http redirect downgrade",
            )));
        }
    }
    if !crate::policy::is_safe_redirect_url(origin_url, &next_url)
        || !crate::policy::is_safe_redirect_url(current_url, &next_url)
    {
        let target_desc = if forbid_downgrade_and_userinfo {
            crate::auth::storage_state::CanonicalOrigin::from_url(&next_url)
                .map(|o| o.serialized())
                .unwrap_or_else(|_| "disallowed-target".to_string())
        } else {
            next_url.to_string()
        };
        return Err(anyhow::Error::new(TransportError::new(
            TransportErrorKind::RedirectBlocked,
            format!("blocked unsafe redirect to {target_desc}"),
        )));
    }
    if hop == MAX_SIGNED_REDIRECT_HOPS {
        return Err(anyhow::Error::new(TransportError::new(
            TransportErrorKind::LoadError,
            format!("exceeded maximum redirect hops ({MAX_SIGNED_REDIRECT_HOPS})"),
        )));
    }
    Ok(Some(next_url))
}

pub async fn execute_signed_get(
    client: &TransportClient,
    url: &str,
    timeout: std::time::Duration,
    max_body_bytes: usize,
    opts: &RequestHeaderOptions,
    signer: Option<&WebBotAuthSigner>,
) -> Result<HttpResponse> {
    let Some(signer) = signer else {
        return client
            .get_with_request_options(url, timeout, max_body_bytes, opts)
            .await;
    };
    if opts.require_public_capture_headers {
        return Err(anyhow::Error::new(
            crate::transport::PublicCaptureDisallowedError::new(
                PublicCaptureRefusal::AuthenticatedRequest,
                None,
            ),
        ));
    }

    let origin_url = Url::parse(url).map_err(|_| {
        anyhow::Error::new(TransportError::new(
            TransportErrorKind::LoadError,
            "invalid request URL",
        ))
    })?;
    let mut current_url = origin_url.clone();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut chain_evidence = HttpCacheEvidence::default();
    let mut any_hop_signed = false;

    let dynamic_proxy = client.has_dynamic_proxy_routing();

    for hop in 0..=MAX_SIGNED_REDIRECT_HOPS {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::Timeout,
                format!("request timed out after {:?}", timeout),
            )));
        }

        let wba = signer.sign_url(&current_url)?;
        let hop_signed = wba.is_some();
        any_hop_signed |= hop_signed;
        if hop_signed {
            chain_evidence.record_refusal(PublicCaptureRefusal::AuthenticatedRequest);
        }
        let hop_opts = RequestHeaderOptions {
            accept_markdown: opts.accept_markdown,
            referer: safe_hop_referer(opts.referer.as_deref(), &current_url),
            subresource_dest: opts.subresource_dest,
            web_bot_auth: wba,
            disable_redirects: true,
            if_none_match: if hop == 0 {
                opts.if_none_match.clone()
            } else {
                None
            },
            if_modified_since: if hop == 0 {
                opts.if_modified_since.clone()
            } else {
                None
            },
            stateless_anonymous: opts.stateless_anonymous,
            public_only: opts.public_only,
            force_http1: opts.force_http1,
            pdf_max_body_bytes: opts.pdf_max_body_bytes,
            ..Default::default()
        };

        let hop_had_session_cookies = dynamic_proxy
            && !opts.stateless_anonymous
            && client.has_session_cookies_for(&current_url);
        let mut resp = client
            .get_with_request_options(current_url.as_str(), remaining, max_body_bytes, &hop_opts)
            .await?;
        if let Some(refusal) = classify_hop_evidence_refusal(&resp.cache_evidence) {
            chain_evidence.record_refusal(refusal);
        }
        chain_evidence.had_set_cookie_any_hop |= resp.cache_evidence.had_set_cookie_any_hop;
        chain_evidence.any_no_store |= resp.cache_evidence.has_no_store_any_hop();
        resp.cache_evidence.had_set_cookie_any_hop = chain_evidence.had_set_cookie_any_hop;
        resp.cache_evidence.any_no_store = chain_evidence.any_no_store;
        resp.cache_evidence.first_refusal = chain_evidence.first_refusal;
        resp.cache_evidence.disqualified_any_hop = chain_evidence.disqualified_any_hop;

        if opts.disable_redirects {
            return Ok(resp);
        }

        if let Some(next_url) = resolve_hop_redirect(&resp, &origin_url, &current_url, hop, false)?
        {
            if dynamic_proxy {
                let prev_proxied = client.is_proxied_for_url(&current_url);
                let next_proxied = client.is_proxied_for_url(&next_url);
                if prev_proxied != next_proxied {
                    let next_signed = signer.is_url_eligible(&next_url);
                    let has_session_cookies = !opts.stateless_anonymous
                        && (hop_had_session_cookies
                            || client.has_session_cookies_for(&current_url)
                            || client.has_session_cookies_for(&next_url));
                    if any_hop_signed || next_signed || has_session_cookies {
                        return Err(super::proxy_route_boundary_error());
                    }
                }
            }
            current_url = next_url;
            continue;
        }

        return Ok(resp);
    }

    Err(anyhow::Error::new(TransportError::new(
        TransportErrorKind::LoadError,
        format!("exceeded maximum redirect hops ({MAX_SIGNED_REDIRECT_HOPS})"),
    )))
}

/// Hop-by-hop guarded HTTP GET for `AuthenticatedRuntime`.
///
/// - Always uses single-hop cookieless transport (`get_ephemeral_hop`).
/// - Attaches an unserializable `EphemeralAuthHeader` computed strictly from
///   `PinnedCookieJar` per hop (automatically omitting cookies if a redirect
///   leaves `--cookie-domain` or violates `SameSite`/`Secure`/path).
/// - Rejects `https -> http` downgrades and userinfo across the entire chain.
/// - Omits authenticated `Referer` on any origin change.
/// - Applies individual `Set-Cookie` headers (never comma-folded) on both
///   intermediate redirects and final responses into the invocation jar.
#[allow(clippy::too_many_arguments)]
pub async fn execute_guarded_get(
    client: &TransportClient,
    url: &str,
    timeout: std::time::Duration,
    max_body_bytes: usize,
    opts: &RequestHeaderOptions,
    session: &crate::context::AuthenticatedSession,
    purpose: crate::auth::storage_state::RequestPurpose,
    authorized_origin: &crate::auth::storage_state::CanonicalOrigin,
    explicit_initiating_site: Option<&crate::auth::storage_state::SiteKey>,
) -> Result<HttpResponse> {
    use crate::auth::storage_state::{now_unix_secs, CanonicalOrigin, CookieRequestContext};

    let origin_url = Url::parse(url).map_err(|_| {
        anyhow::Error::new(TransportError::new(
            TransportErrorKind::LoadError,
            "invalid request URL",
        ))
    })?;
    let mut current_url = origin_url.clone();
    let initiating_site = explicit_initiating_site
        .cloned()
        .unwrap_or_else(|| authorized_origin.site_key());
    let deadline = tokio::time::Instant::now() + timeout;

    for hop in 0..=MAX_SIGNED_REDIRECT_HOPS {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::Timeout,
                format!("authenticated request timed out after {:?}", timeout),
            )));
        }

        let hop_origin = CanonicalOrigin::from_url(&current_url).map_err(|_| {
            anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                "blocked redirect to disallowed or malformed host",
            ))
        })?;
        // Strict exact-origin enforcement on every authenticated hop BEFORE
        // cookie selection or network I/O (blocks sibling hosts, port changes,
        // cross-origin redirects, and https->http downgrades).
        if hop_origin != *authorized_origin {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!(
                    "blocked authenticated pivot outside authorized origin {}",
                    authorized_origin.serialized()
                ),
            )));
        }

        let hop_opts = RequestHeaderOptions {
            accept_markdown: opts.accept_markdown,
            referer: opts.referer.clone(),
            subresource_dest: opts.subresource_dest,
            web_bot_auth: None,
            disable_redirects: true,
            pdf_max_body_bytes: opts.pdf_max_body_bytes,
            ..Default::default()
        };

        let auth_header = {
            let jar = session.jar.lock().map_err(|_| {
                anyhow::Error::new(TransportError::new(
                    TransportErrorKind::LoadError,
                    "authenticated cookie jar lock poisoned",
                ))
            })?;
            jar.cookie_header_for(
                &hop_origin,
                current_url.path(),
                CookieRequestContext {
                    purpose,
                    initiating_site: Some(&initiating_site),
                    cross_site_redirect_occurred: false,
                },
                now_unix_secs(),
            )
            .map_err(|err| {
                anyhow::Error::new(TransportError::new(
                    TransportErrorKind::LoadError,
                    err.to_string(),
                ))
            })?
        };

        let resp = client
            .get_ephemeral_hop(
                current_url.as_str(),
                remaining,
                max_body_bytes,
                &hop_opts,
                auth_header.as_ref(),
            )
            .await?;
        drop(auth_header);

        if !resp.set_cookies.is_empty() {
            if let Ok(mut jar) = session.jar.lock() {
                let refs: Vec<&str> = resp.set_cookies.iter().map(String::as_str).collect();
                jar.apply_set_cookie_headers(
                    &hop_origin,
                    current_url.path(),
                    &refs,
                    now_unix_secs(),
                );
            }
        }

        if opts.disable_redirects {
            return Ok(resp);
        }

        if let Some(next_url) = resolve_hop_redirect(&resp, &origin_url, &current_url, hop, true)? {
            let next_origin = CanonicalOrigin::from_url(&next_url).map_err(|_| {
                anyhow::Error::new(TransportError::new(
                    TransportErrorKind::RedirectBlocked,
                    "blocked redirect to disallowed or malformed host",
                ))
            })?;
            if next_origin != *authorized_origin {
                return Err(anyhow::Error::new(TransportError::new(
                    TransportErrorKind::RedirectBlocked,
                    format!(
                        "blocked authenticated redirect outside authorized origin {}",
                        authorized_origin.serialized()
                    ),
                )));
            }
            current_url = next_url;
            continue;
        }

        return Ok(resp);
    }

    Err(anyhow::Error::new(TransportError::new(
        TransportErrorKind::LoadError,
        format!("exceeded maximum redirect hops ({MAX_SIGNED_REDIRECT_HOPS})"),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{transport_error_kind, ProxyPolicy};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_signer() -> WebBotAuthSigner {
        let jwk = SecretString::new(
            r#"{"kty":"OKP","crv":"Ed25519","d":"nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}"#,
        );
        let agent = SecretString::new("https://agent.example.org/");
        WebBotAuthSigner::from_credentials(&jwk, &agent).unwrap()
    }

    #[tokio::test]
    async fn execute_signed_get_blocks_proxy_direct_boundary_crossings_under_env_proxy() {
        let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let direct_hits = Arc::new(AtomicUsize::new(0));
        let direct_hits_srv = Arc::clone(&direct_hits);
        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_hits_srv = Arc::clone(&proxy_hits);

        let direct_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = direct_listener.accept().await {
                let hits = Arc::clone(&direct_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let resp = "HTTP/1.1 302 Found\r\nLocation: https://127.0.0.1:65433/signed-via-proxy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let proxy_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy_listener.accept().await {
                let hits = Arc::clone(&proxy_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let resp = if first.contains("/to-direct") {
                        "HTTP/1.1 302 Found\r\nLocation: https://direct.example.test/signed-direct\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else if first.contains("/same-side") {
                        "HTTP/1.1 302 Found\r\nLocation: http://proxied.example.test/ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let policy = ProxyPolicy::from_env_vars(
            Some(&format!("http://{proxy_addr}")),
            Some(&format!("http://{proxy_addr}")),
            Some(&format!(
                "127.0.0.1:{}, direct.example.test",
                direct_addr.port()
            )),
        );
        let client =
            TransportClient::new_http1_with_policy(policy, Duration::from_secs(5)).unwrap();

        // 1. Proxied -> NO_PROXY direct crossing when next hop is signed must fail with RedirectBlocked.
        let signer = test_signer();
        let p2d_err = execute_signed_get(
            &client,
            "http://proxied.example.test/to-direct",
            Duration::from_secs(5),
            64 * 1024,
            &RequestHeaderOptions::default(),
            Some(&signer),
        )
        .await
        .unwrap_err();
        assert_eq!(
            transport_error_kind(&p2d_err),
            Some(TransportErrorKind::RedirectBlocked),
            "expected RedirectBlocked on proxy->direct signed redirect, got {p2d_err:?}"
        );
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);

        // 2. NO_PROXY direct -> proxied crossing when next hop is signed must fail with RedirectBlocked
        //    and MUST NOT send any request to the proxy for the second hop.
        let loopback_signer = test_signer().with_allow_loopback_for_test(true);
        let d2p_err = execute_signed_get(
            &client,
            &format!("http://{direct_addr}/start"),
            Duration::from_secs(5),
            64 * 1024,
            &RequestHeaderOptions::default(),
            Some(&loopback_signer),
        )
        .await
        .unwrap_err();
        assert_eq!(
            transport_error_kind(&d2p_err),
            Some(TransportErrorKind::RedirectBlocked),
            "expected RedirectBlocked on direct->proxy signed redirect, got {d2p_err:?}"
        );
        assert_eq!(direct_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            proxy_hits.load(Ordering::SeqCst),
            1,
            "second hop must never touch the proxy after RedirectBlocked"
        );

        // 3. Same-side proxied -> proxied redirect succeeds cleanly.
        let ok = execute_signed_get(
            &client,
            "http://proxied.example.test/same-side",
            Duration::from_secs(5),
            64 * 1024,
            &RequestHeaderOptions::default(),
            Some(&signer),
        )
        .await
        .expect("same-side proxied redirect should succeed");
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body, b"ok");

        direct_srv.abort();
        proxy_srv.abort();
    }

    #[tokio::test]
    async fn execute_signed_get_blocks_unsigned_hop_session_cookies_crossing_proxy_direct_boundary()
    {
        let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let direct_hits = Arc::new(AtomicUsize::new(0));
        let direct_hits_srv = Arc::clone(&direct_hits);
        let direct_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = direct_listener.accept().await {
                let hits = Arc::clone(&direct_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect",
                        )
                        .await;
                });
            }
        });

        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_hits_srv = Arc::clone(&proxy_hits);
        let proxy_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy_listener.accept().await {
                let hits = Arc::clone(&proxy_hits_srv);
                let direct_port = direct_addr.port();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nSet-Cookie: sid=abc; Path=/\r\nLocation: http://127.0.0.1:{direct_port}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        // Plain HTTP hops are never signed by WebBotAuthSigner, so only session-cookie tracking
        // catches the proxy->direct transition here.
        let policy = ProxyPolicy::from_env_vars(
            Some(&format!("http://{proxy_addr}")),
            None,
            Some(&format!("127.0.0.1:{}", direct_addr.port())),
        );
        let client =
            TransportClient::new_http1_with_policy(policy, Duration::from_secs(5)).unwrap();
        let signer = test_signer();

        let err = execute_signed_get(
            &client,
            "http://127.0.0.1:65432/unsigned-cookie-hop",
            Duration::from_secs(5),
            64 * 1024,
            &RequestHeaderOptions::default(),
            Some(&signer),
        )
        .await
        .unwrap_err();
        assert_eq!(
            transport_error_kind(&err),
            Some(TransportErrorKind::RedirectBlocked),
            "unsigned hop with jar cookie crossing proxy->direct must fail closed: {err:?}"
        );
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            direct_hits.load(Ordering::SeqCst),
            0,
            "second hop must never contact direct target"
        );
        assert!(client.has_session_cookies_for(
            &Url::parse(&format!("http://127.0.0.1:{}/final", direct_addr.port())).unwrap()
        ));
        assert!(!client.has_session_cookies_for(&Url::parse("https://other.example/").unwrap()));

        direct_srv.abort();
        proxy_srv.abort();
    }
}
