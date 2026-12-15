mod attach;
mod connect;
mod selector;
mod session;
#[doc(hidden)]
pub mod ws;

use attach::PassiveAttachSession;
use session::{
    CdpSession, RpcCallOutcome, RpcError, RpcEventEnvelope, WebMcpToolsAddedParams,
    WebMcpToolsRemovedParams,
};

use crate::extract::RevealPolicy;
use crate::policy::{is_local_or_private_host, is_loopback_host};
use crate::transport::reveal::BrowserCaptureMetadata;
use anyhow::Result;
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use url::Url;
use ws::WsError;

use super::{ResponseTooLargeError, TransportError, TransportErrorKind};
use crate::auth::storage_state::{CanonicalOrigin, CdpCookieSeed, CookieDomainPin};
use crate::auth::{resolve_credentials, CredentialProvider, SecretString};
use crate::extract::webmcp::sanitize_webmcp_tool;
use crate::extract::{WebMcpToolAnnotations, WebMcpToolDescriptor, WebMcpToolSource};
use crate::policy::source::canonical_url_host;

pub const MAX_HTML_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_UNSOLICITED_EVENTS: usize = 16_384;
pub const MAX_EVENT_BYTES: usize = 32 * 1024 * 1024;

const TEARDOWN_GRACE: Duration = Duration::from_millis(500);
const SELECTOR_POLL_INTERVAL: Duration = Duration::from_millis(100);
pub(super) const EARLY_GATE_RECHECK_INTERVAL: Duration = Duration::from_millis(500);
const PAGE_STATE_POLL_INTERVAL: Duration = Duration::from_millis(125);
const PAGE_STATE_MAX_WAIT: Duration = Duration::from_millis(1000);
const PAGE_STATE_FALLBACK_SETTLE: Duration = Duration::from_millis(250);
const CDP_ERR_METHOD_NOT_FOUND: i64 = -32601;
const CDP_ERR_SERVER_ERROR: i64 = -32000;

pub(super) enum WaitForSelectorOutcome {
    Matched,
    EarlyGate(String),
}

/// Secret-redacted authenticated session seed for disposable CDP
/// `BrowserContext` rendering (Milestone 9 §4.2).
pub struct CdpAuthSeed {
    pub authorized_origin: CanonicalOrigin,
    pub pin: CookieDomainPin,
    pub cookies: Vec<CdpCookieSeed>,
    pub local_storage: Vec<(String, SecretString)>,
}

impl fmt::Debug for CdpAuthSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpAuthSeed")
            .field("authorized_origin", &self.authorized_origin)
            .field("pin", &self.pin)
            .field("cookie_count", &self.cookies.len())
            .field("local_storage_count", &self.local_storage.len())
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
pub struct CdpRenderOptions {
    pub wait_for_selector: Option<String>,
    pub capture_axtree: bool,
    pub max_response_bytes: usize,
    pub allow_local_targets: bool,
    pub reveal: RevealPolicy,
    pub scroll_steps: usize,
    pub auth_seed: Option<Arc<CdpAuthSeed>>,
}

#[derive(Debug, Clone)]
pub struct CdpRenderResult {
    pub html: String,
    pub final_url: String,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub link_header: Option<String>,
    pub(crate) diagnostics: super::DiagnosticHeaders,
    pub axtree_text: Option<String>,
    pub imperative_tools: Vec<WebMcpToolDescriptor>,
    pub capture_meta: BrowserCaptureMetadata,
}

#[derive(Clone)]
pub struct CdpRenderer {
    cdp_url: String,
    state_dir: PathBuf,
    proxy: Option<String>,
    env_only_access_creds: bool,
    // Each browser owner holds one receiver until its teardown finishes.
    owners: tokio::sync::watch::Sender<()>,
}

impl fmt::Debug for CdpRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpRenderer")
            .field("cdp_url", &self.cdp_url_display())
            .field("state_dir", &self.state_dir)
            .field("has_proxy", &self.proxy.is_some())
            .field("env_only_access_creds", &self.env_only_access_creds)
            .finish_non_exhaustive()
    }
}

impl CdpRenderer {
    pub fn new(cdp_url: impl Into<String>, state_dir: PathBuf, proxy: Option<String>) -> Self {
        Self {
            cdp_url: cdp_url.into(),
            state_dir,
            proxy,
            env_only_access_creds: false,
            owners: tokio::sync::watch::channel(()).0,
        }
    }

    pub fn with_env_only_access_creds(mut self, env_only: bool) -> Self {
        self.env_only_access_creds = env_only;
        self
    }

    pub fn cdp_url_display(&self) -> String {
        sanitize_cdp_url_for_display(&self.cdp_url)
    }

    pub async fn render(
        &self,
        url: &str,
        options: &CdpRenderOptions,
        timeout: Duration,
    ) -> Result<CdpRenderResult> {
        if self.proxy.is_some() {
            return Err(cdp_err(
                TransportErrorKind::Network,
                "CDP renderer refuses to connect while --proxy is configured",
            ));
        }

        let cdp_url = if options.auth_seed.is_some() {
            validate_browser_cdp_url(&self.cdp_url)?
        } else {
            validate_cdp_url(&self.cdp_url)?
        };
        let allow_local_targets = options.allow_local_targets
            || options
                .auth_seed
                .as_deref()
                .is_some_and(|seed| seed.pin.is_localhost());
        let mut effective_opts = options.clone();
        effective_opts.allow_local_targets = allow_local_targets;
        let target_url = validate_target_url(url, &cdp_url, &effective_opts)?;

        if let Some(selector) = options.wait_for_selector.as_deref() {
            if !selector::is_valid_css_selector(selector) {
                return Err(cdp_err(
                    TransportErrorKind::InvalidSelector,
                    format!("invalid CSS selector for --wait-for-selector: {selector}"),
                ));
            }
        }

        if timeout.is_zero() {
            return Err(cdp_err(
                TransportErrorKind::Timeout,
                format!("CDP render timed out before connecting for {url}"),
            ));
        }

        let deadline = Instant::now() + timeout;
        let is_page_endpoint = cdp_url.path().starts_with("/devtools/page/");
        let needs_layout = options.capture_axtree
            || options.reveal != RevealPolicy::None
            || options.scroll_steps > 0;
        let ws_url = prepare_cdp_ws_url(&cdp_url, needs_layout, is_page_endpoint);

        let (ws_stream, peer_ip, port) = self
            .connect_cdp_ws(&ws_url, Some(&target_url), url, deadline)
            .await?;

        let mut session = CdpSession::new(
            ws_stream,
            deadline,
            cdp_url,
            peer_ip,
            port,
            target_url,
            allow_local_targets,
            is_page_endpoint,
            options.auth_seed.clone(),
        );

        // Dropping a render must stop acquisition without dropping the session
        // in the middle of closing an owned target or disposing its context.
        let owner = self.owners.subscribe();
        let (mut tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                _ = tx.closed() => None,
                result = session.execute(&effective_opts) => Some(result),
            };
            let teardown = session.teardown().await;
            if let Some(result) = outcome {
                let _ = tx.send(result.and_then(|page| teardown.map(|()| page)));
            }
            drop(owner);
        });
        rx.await
            .map_err(|_| cdp_err(TransportErrorKind::Network, "CDP session stopped"))?
    }

    pub(crate) async fn drain(&self) {
        // A shared renderer may still serve another client. Never wait for
        // that client's full navigation deadline when this session ends.
        let _ = tokio::time::timeout(TEARDOWN_GRACE * 2, self.owners.closed()).await;
    }

    /// Snapshot an already-loaded loopback `/devtools/page/<id>` tab passively without navigating,
    /// mutating layout, intercepting requests, or closing the target.
    pub async fn render_attached(
        &self,
        expected_origin: Option<&str>,
        options: &CdpRenderOptions,
        timeout: Duration,
    ) -> Result<CdpRenderResult> {
        if self.proxy.is_some() {
            return Err(cdp_err(
                TransportErrorKind::Network,
                "CDP renderer refuses to connect while --proxy is configured",
            ));
        }

        let cdp_url = validate_loopback_page_cdp_url(&self.cdp_url)?;
        let expected_url = match expected_origin {
            Some(raw) => Some(validate_target_url(raw, &cdp_url, options)?),
            None => None,
        };

        if let Some(selector) = options.wait_for_selector.as_deref() {
            if !selector::is_valid_css_selector(selector) {
                return Err(cdp_err(
                    TransportErrorKind::InvalidSelector,
                    format!("invalid CSS selector for --wait-for-selector: {selector}"),
                ));
            }
        }

        if timeout.is_zero() {
            return Err(cdp_err(
                TransportErrorKind::Timeout,
                "CDP passive attach timed out before connecting",
            ));
        }

        let display_target = expected_origin.unwrap_or("attached-cdp-page");
        let deadline = Instant::now() + timeout;
        let (ws_stream, peer_ip, port) = self
            .connect_cdp_ws(&cdp_url, expected_url.as_ref(), display_target, deadline)
            .await?;

        let mut session =
            PassiveAttachSession::new(ws_stream, deadline, cdp_url, peer_ip, port, expected_url);

        let outcome = session.execute(options).await;
        session.teardown().await;
        outcome
    }
}

/// Validate a loopback `ws://` `/devtools/page/<nonempty-id>` CDP endpoint for passive attach.
/// Positively validates a browser-level `/devtools/browser` CDP endpoint
/// required for authenticated disposable `BrowserContext` isolation.
pub fn validate_browser_cdp_url(raw: &str) -> Result<Url> {
    let parsed = validate_cdp_url(raw)?;
    let path = parsed.path();
    let is_browser_endpoint = path == "/devtools/browser"
        || path
            .strip_prefix("/devtools/browser/")
            .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'));
    if !is_browser_endpoint {
        return Err(cdp_err(
            TransportErrorKind::ProtocolMismatch,
            "authenticated --render cdp requires a browser-level /devtools/browser CDP endpoint (page-level /devtools/page endpoints are rejected)",
        ));
    }
    Ok(parsed)
}

pub fn validate_loopback_page_cdp_url(raw: &str) -> Result<Url> {
    let parsed = validate_cdp_url(raw)?;
    if parsed.scheme() != "ws" {
        return Err(cdp_err(
            TransportErrorKind::Network,
            "passive --no-navigate attach supports only loopback ws:// CDP endpoints",
        ));
    }
    let Some(page_id) = parsed.path().strip_prefix("/devtools/page/") else {
        return Err(cdp_err(
            TransportErrorKind::Network,
            "passive --no-navigate attach requires a /devtools/page/<id> CDP endpoint",
        ));
    };
    if page_id.is_empty() || page_id.contains('/') {
        return Err(cdp_err(
            TransportErrorKind::Network,
            "passive --no-navigate attach requires a non-empty single-segment page ID in /devtools/page/<id>",
        ));
    }
    Ok(parsed)
}

pub fn validate_cdp_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(cdp_err(
            TransportErrorKind::Network,
            "CDP URL must not be empty",
        ));
    }
    let parsed =
        Url::parse(trimmed).map_err(|_| cdp_err(TransportErrorKind::Network, "invalid CDP URL"))?;
    let scheme = parsed.scheme();
    if scheme != "ws" && scheme != "wss" {
        return Err(cdp_err(
            TransportErrorKind::Network,
            "CDP URL scheme must be ws:// or wss://",
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(cdp_err(
            TransportErrorKind::Network,
            "CDP URL must include a host",
        ));
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(cdp_err(
            TransportErrorKind::Network,
            "CDP URL must not embed userinfo credentials",
        ));
    }
    if parsed.fragment().is_some() {
        return Err(cdp_err(
            TransportErrorKind::Network,
            "CDP URL must not include a fragment",
        ));
    }
    if scheme == "ws" && !is_loopback_host(host) {
        return Err(cdp_err(
            TransportErrorKind::Network,
            "plaintext ws:// CDP URL is permitted for loopback hosts only; use wss:// for remote endpoints",
        ));
    }
    Ok(parsed)
}

pub fn sanitize_cdp_url_for_display(raw: &str) -> String {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return "[invalid-cdp-url]".to_string();
    };
    let Some(formatted_host) = canonical_url_host(&parsed) else {
        return "[invalid-cdp-url]".to_string();
    };
    match parsed.port() {
        Some(port) => format!(
            "{}://{formatted_host}:{port}{}",
            parsed.scheme(),
            parsed.path()
        ),
        None => format!("{}://{formatted_host}{}", parsed.scheme(), parsed.path()),
    }
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn prepare_cdp_ws_url(cdp_url: &Url, needs_layout: bool, is_page_endpoint: bool) -> Url {
    let mut ws_url = cdp_url.clone();
    if !needs_layout && !is_page_endpoint {
        let has_layout = ws_url.query_pairs().any(|(k, _)| k == "layout");
        if !has_layout {
            ws_url.query_pairs_mut().append_pair("layout", "off");
        }
    }
    ws_url
}

fn origin_and_path_changed(before: &str, after: &str) -> bool {
    let Ok(b) = Url::parse(before) else {
        return before != after;
    };
    let Ok(a) = Url::parse(after) else {
        return true;
    };
    b.scheme() != a.scheme()
        || b.host_str() != a.host_str()
        || b.port_or_known_default() != a.port_or_known_default()
        || b.path() != a.path()
}

fn resolve_cdp_access_headers_env_only(cdp_url: &Url) -> Result<Option<(String, String)>> {
    let read_env = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    finalize_cdp_access_tuple(
        cdp_url,
        read_env("PLEB_CDP_ACCESS_CLIENT_ID"),
        read_env("PLEB_CDP_ACCESS_CLIENT_SECRET"),
        read_env("PLEB_CDP_ACCESS_HOST"),
        false,
    )
}

fn resolve_cdp_access_headers(state_dir: &Path, cdp_url: &Url) -> Result<Option<(String, String)>> {
    let resolved = resolve_credentials(
        state_dir,
        &[
            CredentialProvider::CdpAccessClientId,
            CredentialProvider::CdpAccessClientSecret,
            CredentialProvider::CdpAccessHost,
        ],
    )
    .map_err(|e| {
        cdp_err(
            TransportErrorKind::Network,
            format!("failed to resolve CDP Access credentials: {e}"),
        )
    })?;
    let get = |p| resolved.get(&p).map(|c| c.value.as_str().to_string());
    finalize_cdp_access_tuple(
        cdp_url,
        get(CredentialProvider::CdpAccessClientId),
        get(CredentialProvider::CdpAccessClientSecret),
        get(CredentialProvider::CdpAccessHost),
        true,
    )
}

fn finalize_cdp_access_tuple(
    cdp_url: &Url,
    id: Option<String>,
    secret: Option<String>,
    host: Option<String>,
    list_missing: bool,
) -> Result<Option<(String, String)>> {
    match (id, secret, host) {
        (None, None, None) => Ok(None),
        (Some(id), Some(secret), Some(host)) => {
            Ok(cdp_access_host_matches(cdp_url, &host).then_some((id, secret)))
        }
        (id, secret, host) if list_missing => {
            let missing: Vec<&str> = [
                (id.is_none(), CredentialProvider::CdpAccessClientId.as_str()),
                (
                    secret.is_none(),
                    CredentialProvider::CdpAccessClientSecret.as_str(),
                ),
                (host.is_none(), CredentialProvider::CdpAccessHost.as_str()),
            ]
            .into_iter()
            .filter_map(|(absent, name)| absent.then_some(name))
            .collect();
            Err(cdp_err(
                TransportErrorKind::Network,
                format!(
                    "incomplete CDP Access configuration; missing: {}",
                    missing.join(", ")
                ),
            ))
        }
        _ => Err(cdp_err(
            TransportErrorKind::Network,
            "incomplete CDP Access environment configuration",
        )),
    }
}

fn cdp_access_host_matches(cdp_url: &Url, allowed_host: &str) -> bool {
    let trimmed = allowed_host.trim().to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.contains("://")
        || trimmed.contains('/')
        || trimmed.contains('@')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.bytes().any(|b| b.is_ascii_whitespace())
    {
        return false;
    }

    let Ok(allowed_parsed) = Url::parse(&format!("wss://{trimmed}")) else {
        return false;
    };
    let (Some(allowed_host_norm), Some(cdp_host_norm)) = (
        canonical_url_host(&allowed_parsed),
        canonical_url_host(cdp_url),
    ) else {
        return false;
    };
    if cdp_host_norm != allowed_host_norm {
        return false;
    }

    match allowed_parsed.port() {
        Some(expected_port) => cdp_url.port_or_known_default() == Some(expected_port),
        None => true,
    }
}

fn validate_target_url(url: &str, cdp_url: &Url, options: &CdpRenderOptions) -> Result<Url> {
    let parsed = Url::parse(url).map_err(|e| {
        cdp_err(
            TransportErrorKind::LoadError,
            format!("invalid target URL: {e}"),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(cdp_err(
            TransportErrorKind::LoadError,
            format!(
                "unsupported URL scheme {:?} for CDP render (only http and https)",
                parsed.scheme()
            ),
        ));
    }
    let Some(target_host) = parsed.host_str() else {
        return Err(cdp_err(
            TransportErrorKind::LoadError,
            "target URL must include a host",
        ));
    };
    if is_url_self_ssrf(&parsed, cdp_url) {
        return Err(cdp_err(
            TransportErrorKind::RedirectBlocked,
            "target URL matches the configured CDP endpoint (self-SSRF blocked)",
        ));
    }
    if cdp_url.scheme() == "wss"
        && !options.allow_local_targets
        && is_local_or_private_host(target_host)
    {
        return Err(cdp_err(
            TransportErrorKind::RedirectBlocked,
            "remote wss:// CDP renderer refuses local or private target URLs",
        ));
    }
    Ok(parsed)
}

fn is_url_self_ssrf(target: &Url, cdp_url: &Url) -> bool {
    let (Some(target_norm), Some(cdp_norm)) =
        (canonical_url_host(target), canonical_url_host(cdp_url))
    else {
        return false;
    };
    let (Some(target_port), Some(cdp_port)) = (
        target.port_or_known_default(),
        cdp_url.port_or_known_default(),
    ) else {
        return false;
    };
    target_port == cdp_port
        && (target_norm == cdp_norm
            || (is_loopback_host(&target_norm) && is_loopback_host(&cdp_norm)))
}

fn is_ip_self_ssrf(target: &Url, cdp_peer_ip: IpAddr, cdp_port: u16) -> bool {
    if target.port_or_known_default() != Some(cdp_port) {
        return false;
    }
    let Some(host) = target.host_str() else {
        return false;
    };
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(target_ip) = trimmed.parse::<IpAddr>() {
        return canonical_ip(target_ip) == canonical_ip(cdp_peer_ip);
    }
    false
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

async fn run_before<F, T, E>(
    deadline: Instant,
    fut: F,
    phase: &str,
    url: &str,
) -> std::result::Result<T, anyhow::Error>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
    E: Into<anyhow::Error>,
{
    let now = Instant::now();
    if now >= deadline {
        return Err(anyhow::Error::new(TransportError::new(
            TransportErrorKind::Timeout,
            format!("{phase} timed out for {url}"),
        )));
    }
    match tokio::time::timeout_at(deadline, fut).await {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(err)) => Err(err.into()),
        Err(_) => Err(anyhow::Error::new(TransportError::new(
            TransportErrorKind::Timeout,
            format!("{phase} timed out for {url}"),
        ))),
    }
}

fn cdp_err(kind: TransportErrorKind, msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(TransportError::new(kind, msg))
}

fn rpc_failure_err(method: &str, err: &RpcError, other_kind: TransportErrorKind) -> anyhow::Error {
    let kind = if err.code == CDP_ERR_METHOD_NOT_FOUND {
        TransportErrorKind::ProtocolMismatch
    } else {
        other_kind
    };
    cdp_err(
        kind,
        format!("{method} failed ({}): {}", err.code, err.message),
    )
}

fn parse_event_params<T: for<'de> Deserialize<'de>>(raw: &str) -> Option<T> {
    serde_json::from_str::<RpcEventEnvelope<T>>(raw)
        .ok()
        .and_then(|ev| ev.params)
}

fn ingest_webmcp_tools_added(
    raw: &str,
    main_frame_id: Option<&str>,
    cdp_tools: &mut Vec<WebMcpToolDescriptor>,
) {
    let Some(main_fid) = main_frame_id else {
        return;
    };
    let Some(params) = parse_event_params::<WebMcpToolsAddedParams>(raw) else {
        return;
    };
    for tool in params.tools {
        if tool.frame_id.as_deref() != Some(main_fid) {
            continue;
        }
        let source = if tool.backend_node_id.is_some_and(|id| id > 0) {
            WebMcpToolSource::Declarative
        } else {
            WebMcpToolSource::Imperative
        };
        let annotations = WebMcpToolAnnotations {
            read_only: tool.annotations.as_ref().and_then(|a| a.read_only),
            autosubmit: tool.annotations.as_ref().and_then(|a| a.autosubmit),
            untrusted_content: Some(true),
        };
        let descriptor = WebMcpToolDescriptor {
            name: tool.name,
            description: tool.description,
            title: tool.title,
            source,
            input_schema: tool.input_schema,
            annotations: Some(annotations),
            action_url: None,
            method: None,
        };
        if let Some(clean) = sanitize_webmcp_tool(descriptor) {
            if let Some(existing) = cdp_tools.iter_mut().find(|t| t.name == clean.name) {
                *existing = clean;
            } else {
                cdp_tools.push(clean);
            }
        }
    }
}

fn remove_webmcp_tools(
    raw: &str,
    main_frame_id: Option<&str>,
    cdp_tools: &mut Vec<WebMcpToolDescriptor>,
) {
    let Some(main_fid) = main_frame_id else {
        return;
    };
    let Some(params) = parse_event_params::<WebMcpToolsRemovedParams>(raw) else {
        return;
    };
    for removed in params.tools {
        if removed.frame_id.as_deref() == Some(main_fid) {
            cdp_tools.retain(|t| t.name != removed.name);
        }
    }
}

fn format_bounded_axtree_outcome(
    outcome: RpcCallOutcome<serde_json::Value>,
    max_bytes: usize,
) -> Result<String> {
    match outcome {
        RpcCallOutcome::Ok(val) => {
            let raw_json = serde_json::to_string(&val).map_err(|e| {
                cdp_err(
                    TransportErrorKind::ProtocolMismatch,
                    format!("failed to serialize Accessibility.getFullAXTree payload: {e}"),
                )
            })?;
            if raw_json.len() > max_bytes {
                return Err(anyhow::Error::new(ResponseTooLargeError {
                    limit_bytes: max_bytes,
                }));
            }
            crate::extract::axtree::format_axtree_from_cdp_json(&raw_json)
        }
        RpcCallOutcome::RpcErr(err) if err.code == CDP_ERR_SERVER_ERROR => {
            Err(anyhow::Error::new(ResponseTooLargeError {
                limit_bytes: max_bytes,
            }))
        }
        RpcCallOutcome::RpcErr(err) => Err(rpc_failure_err(
            "Accessibility.getFullAXTree",
            &err,
            TransportErrorKind::LoadError,
        )),
    }
}

fn map_connect_io_or_transport(err: anyhow::Error, _url: &str) -> anyhow::Error {
    if err.is::<TransportError>() {
        return err;
    }
    cdp_err(
        TransportErrorKind::Network,
        format!("CDP TCP connect failed: {err}"),
    )
}

fn map_ws_or_transport_error(err: anyhow::Error, url: &str) -> anyhow::Error {
    if err.is::<TransportError>() {
        return err;
    }
    match err.downcast::<WsError>() {
        Ok(ws_err) => map_ws_error(ws_err, url),
        Err(other) => cdp_err(
            TransportErrorKind::Network,
            format!("CDP WebSocket error: {other}"),
        ),
    }
}

fn map_ws_error(err: WsError, _url: &str) -> anyhow::Error {
    match err {
        WsError::HttpStatus(status) => cdp_err(
            TransportErrorKind::Network,
            format!("CDP WebSocket upgrade failed with HTTP {status}"),
        ),
        WsError::Capacity(_) => cdp_err(
            TransportErrorKind::ResponseTooLarge,
            "CDP WebSocket message or frame exceeded 64 MiB limit",
        ),
        WsError::Protocol(proto) => cdp_err(
            TransportErrorKind::ProtocolMismatch,
            format!("CDP WebSocket protocol error: {proto}"),
        ),
        WsError::Tls(_) => cdp_err(
            TransportErrorKind::Network,
            "CDP WebSocket TLS handshake or transport failed",
        ),
        WsError::Io(io_err) => cdp_err(
            TransportErrorKind::Network,
            format!("CDP WebSocket I/O error: {}", io_err.kind()),
        ),
        WsError::InvalidRequest(_) => cdp_err(
            TransportErrorKind::Network,
            "invalid CDP WebSocket URL or handshake headers",
        ),
        WsError::Closed => cdp_err(
            TransportErrorKind::Network,
            "CDP WebSocket connection closed",
        ),
    }
}

fn origin_tuple(url: &Url) -> Option<(String, String, u16)> {
    let host = canonical_url_host(url)?;
    let port = url.port_or_known_default()?;
    Some((url.scheme().to_ascii_lowercase(), host, port))
}

fn header_case_insensitive(headers: &HashMap<String, String>, needle: &str) -> Option<String> {
    let mut matches = Vec::new();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case(needle) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                matches.push(trimmed);
            }
        }
    }
    if matches.is_empty() {
        None
    } else {
        Some(matches.join(", "))
    }
}

fn normalize_link_header(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{set_credential, CredentialStorage};
    use crate::transport::transport_error_kind;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_state_dir() -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!(
            "/tmp/pleb-t-{}-cdpunit-{}",
            std::process::id(),
            seq
        ));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    #[test]
    fn cdp_url_validation_redaction_and_layout_param_rules() {
        assert!(validate_cdp_url("ws://127.0.0.1:8787/devtools/browser?token=secret").is_ok());
        assert!(validate_cdp_url("ws://localhost:9222/devtools/page/abc").is_ok());
        assert!(validate_cdp_url("ws://[::1]:8787/devtools/browser").is_ok());
        assert!(validate_cdp_url("wss://kitesurf.example.com/devtools/browser?token=abc").is_ok());

        for bad in [
            "",
            "http://127.0.0.1:8787/devtools/browser",
            "ws://example.com/devtools/browser",
            "ws://10.0.0.5:8787/devtools/browser",
            "wss://user:pass@kitesurf.example.com/devtools/browser",
            "wss://kitesurf.example.com/devtools/browser#frag",
        ] {
            assert!(validate_cdp_url(bad).is_err(), "expected invalid: {bad}");
        }

        let renderer = CdpRenderer::new(
            "wss://Kitesurf.Example.com:8443/devtools/browser?token=supersecret",
            PathBuf::from("/tmp"),
            None,
        );
        let displayed = renderer.cdp_url_display();
        assert_eq!(
            displayed,
            "wss://kitesurf.example.com:8443/devtools/browser"
        );
        assert!(!displayed.contains("supersecret"));
        let dbg = format!("{renderer:?}");
        assert!(!dbg.contains("supersecret"));

        let browser_url = Url::parse("ws://127.0.0.1:8787/devtools/browser").unwrap();
        assert_eq!(
            prepare_cdp_ws_url(&browser_url, false, false).as_str(),
            "ws://127.0.0.1:8787/devtools/browser?layout=off"
        );
        assert_eq!(
            prepare_cdp_ws_url(&browser_url, true, false).as_str(),
            "ws://127.0.0.1:8787/devtools/browser"
        );
        let page_url = Url::parse("ws://127.0.0.1:8787/devtools/page/123").unwrap();
        assert_eq!(
            prepare_cdp_ws_url(&page_url, false, true).as_str(),
            "ws://127.0.0.1:8787/devtools/page/123"
        );
    }

    #[test]
    fn cdp_access_headers_are_host_scoped_and_fail_on_partial_tuple() {
        let dir = temp_state_dir();
        let wss_match = Url::parse("wss://worker.example.com/devtools/browser").unwrap();
        let wss_other = Url::parse("wss://other.example.com/devtools/browser").unwrap();
        let wss_port_match = Url::parse("wss://worker.example.com:8443/devtools/browser").unwrap();

        // None set -> Ok(None).
        assert!(resolve_cdp_access_headers(&dir, &wss_match)
            .unwrap()
            .is_none());

        // Partial tuple -> fail loud.
        set_credential(
            &dir,
            CredentialProvider::CdpAccessClientId,
            "id-123",
            CredentialStorage::File,
        )
        .unwrap();
        let err = resolve_cdp_access_headers(&dir, &wss_match).unwrap_err();
        assert_eq!(
            transport_error_kind(&err),
            Some(TransportErrorKind::Network)
        );

        // Complete tuple -> attaches only on matching host (case-insensitive).
        set_credential(
            &dir,
            CredentialProvider::CdpAccessClientSecret,
            "secret-456",
            CredentialStorage::File,
        )
        .unwrap();
        set_credential(
            &dir,
            CredentialProvider::CdpAccessHost,
            "Worker.Example.Com",
            CredentialStorage::File,
        )
        .unwrap();

        let headers = resolve_cdp_access_headers(&dir, &wss_match)
            .unwrap()
            .unwrap();
        assert_eq!(headers.0, "id-123");
        assert_eq!(headers.1, "secret-456");

        assert!(resolve_cdp_access_headers(&dir, &wss_other)
            .unwrap()
            .is_none());

        // Host:port restriction checks port too.
        set_credential(
            &dir,
            CredentialProvider::CdpAccessHost,
            "worker.example.com:8443",
            CredentialStorage::File,
        )
        .unwrap();
        assert!(resolve_cdp_access_headers(&dir, &wss_port_match)
            .unwrap()
            .is_some());
        assert!(resolve_cdp_access_headers(&dir, &wss_match)
            .unwrap()
            .is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_101_http_upgrade_error_omits_headers_and_body() {
        let mapped = map_ws_error(
            WsError::HttpStatus(403),
            "https://example.com?token=secret-query",
        );
        assert_eq!(
            transport_error_kind(&mapped),
            Some(TransportErrorKind::Network)
        );
        let msg = mapped.to_string();
        assert!(msg.contains("403"));
        assert!(!msg.contains("secret-query"));
    }
}
