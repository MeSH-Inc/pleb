use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::classify::{
    classify_rendered_html, detect_interstitial_challenge_with_parsed, ResponseClassification,
};
use crate::extract::{self, ParsedHtml};
use crate::fetch::{run_projection, AcquiredPage, ContentOutcome, FetchAttemptTrace, FetchError};
use crate::policy::{BlockReason, EscalationBackend};
use crate::runtime::{Acquisition, RuntimeContext};
use crate::transport::cdp::{CdpRenderOptions, CdpRenderResult, CdpRenderer};
use crate::transport::cef::{CefRenderOptions, CefRenderResult, CefRenderer};
use crate::transport::{
    transport_error_kind, DiagnosticHeaders, PublicCaptureDisallowedError, ResponseTooLargeError,
    TransportErrorKind, DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES,
};

pub(super) enum RendererEscalation {
    Completed(Box<std::result::Result<AcquiredPage, FetchError>>),
    Unavailable(FetchError),
    RenderFailed(FetchError),
}

pub(super) struct BrowserEscalationRequest<'a> {
    pub(super) backend: EscalationBackend,
    pub(super) cdp_renderer: Option<&'a CdpRenderer>,
    pub(super) site_key: &'a str,
    pub(super) url: &'a str,
    pub(super) wait_for_selector: Option<&'a str>,
    pub(super) required_for: Option<&'a str>,
}

pub(super) struct BrowserEscalationAttempt {
    pub(super) backend: &'static str,
    pub(super) outcome: RendererEscalation,
}

pub(super) async fn try_browser_escalation(
    ctx: &dyn Acquisition,
    req: BrowserEscalationRequest<'_>,
    trace: Option<&mut FetchAttemptTrace>,
) -> Option<BrowserEscalationAttempt> {
    let (backend, outcome) = match req.backend {
        EscalationBackend::Cef => {
            if let Some(t) = trace {
                t.escalated = true;
                t.set_strategy("cef");
            }
            (
                "CEF",
                try_cef_escalation(
                    ctx.anonymous()?,
                    req.site_key,
                    req.url,
                    req.wait_for_selector,
                    req.required_for,
                )
                .await,
            )
        }
        EscalationBackend::Cdp => {
            let cdp = req.cdp_renderer?;
            if let Some(t) = trace {
                t.escalated = true;
                t.set_strategy("cdp");
            }
            (
                "CDP",
                try_cdp_escalation(ctx, cdp, req.site_key, req.url, req.wait_for_selector).await,
            )
        }
        EscalationBackend::None => return None,
    };
    Some(BrowserEscalationAttempt { backend, outcome })
}

pub(super) async fn try_cef_escalation(
    ctx: &RuntimeContext,
    site_key: &str,
    url: &str,
    wait_for_selector: Option<&str>,
    required_for: Option<&str>,
) -> RendererEscalation {
    match render_cef_checked(
        &ctx.cef,
        url,
        wait_for_selector,
        crate::extract::RevealPolicy::None,
        0,
        ctx.config.cef_timeout,
    )
    .await
    {
        Ok((cef_res, parsed_html)) => {
            let result = match classify_cef_result(ctx, url, cef_res, parsed_html, true).await {
                Err(err) if opened_pdf_url(&err).is_some() => {
                    return RendererEscalation::RenderFailed(err);
                }
                result => result,
            };
            if wait_for_selector.is_none()
                && result
                    .as_ref()
                    .is_ok_and(|page| page.content_outcome == ContentOutcome::Complete)
            {
                ctx.site_cache.record_cef(site_key, required_for);
            }
            RendererEscalation::Completed(Box::new(result))
        }
        Err(err @ FetchError::CefUnavailable(_)) => RendererEscalation::Unavailable(err),
        Err(err @ FetchError::Challenge { .. }) => {
            RendererEscalation::Completed(Box::new(Err(err)))
        }
        Err(err) if is_non_fallback_render_error(&err) => {
            RendererEscalation::Completed(Box::new(Err(err)))
        }
        Err(err) => RendererEscalation::RenderFailed(err),
    }
}

pub(super) struct CdpAcquireParams<'a> {
    pub(super) site_key: &'a str,
    pub(super) url: &'a str,
    pub(super) wait_for_selector: Option<&'a str>,
    pub(super) reveal: crate::extract::RevealPolicy,
    pub(super) scroll_steps: usize,
    pub(super) escalated: bool,
}

pub(super) struct RenderedClassification<'a> {
    pub(super) site_key: Option<&'a str>,
    pub(super) requested_url: &'a str,
    pub(super) strategy: &'static str,
    pub(super) final_url: String,
    pub(super) status_code: u16,
    pub(super) html: String,
    pub(super) content_type: Option<String>,
    pub(super) capture_meta: crate::transport::BrowserCaptureMetadata,
    pub(super) escalated: bool,
}

pub(super) async fn try_cdp_escalation(
    ctx: &dyn Acquisition,
    cdp: &CdpRenderer,
    site_key: &str,
    url: &str,
    wait_for_selector: Option<&str>,
) -> RendererEscalation {
    match acquire_via_cdp(
        ctx,
        cdp,
        CdpAcquireParams {
            site_key,
            url,
            wait_for_selector,
            reveal: crate::extract::RevealPolicy::None,
            scroll_steps: 0,
            escalated: true,
        },
    )
    .await
    {
        Ok(page) => RendererEscalation::Completed(Box::new(Ok(page))),
        Err(err @ FetchError::CdpUnavailable(_)) => RendererEscalation::Unavailable(err),
        Err(
            err @ (FetchError::Blocked { .. }
            | FetchError::Challenge { .. }
            | FetchError::HttpError { .. }),
        ) => RendererEscalation::Completed(Box::new(Err(err))),
        Err(err) if is_non_fallback_render_error(&err) => {
            RendererEscalation::Completed(Box::new(Err(err)))
        }
        Err(err) => {
            if matches!(err, FetchError::Timeout { .. }) {
                ctx.forget_site(site_key);
            }
            RendererEscalation::RenderFailed(err)
        }
    }
}

pub(super) async fn acquire_via_cdp(
    ctx: &dyn Acquisition,
    cdp: &CdpRenderer,
    params: CdpAcquireParams<'_>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let CdpAcquireParams {
        site_key,
        url,
        wait_for_selector,
        reveal,
        scroll_steps,
        escalated,
    } = params;
    let max_bytes = ctx
        .max_response_bytes()
        .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
    let auth_seed = if let Some(session) = ctx.auth_session() {
        let parsed = url::Url::parse(url).map_err(|e| FetchError::InvalidUrl(e.to_string()))?;
        let jar = session
            .jar
            .lock()
            .map_err(|_| FetchError::Transport(anyhow::anyhow!("cookie jar lock poisoned")))?;
        let authorized_origin = jar
            .pin()
            .validate_target_url(&parsed)
            .map_err(|e| FetchError::InvalidUrl(e.to_string()))?;
        let now = crate::auth::storage_state::now_unix_secs();
        jar.ensure_usable_for_cdp(&authorized_origin, now)
            .map_err(|e| FetchError::InvalidUrl(e.to_string()))?;
        let local_storage = jar
            .local_storage_for(&authorized_origin)
            .map(|entries| {
                entries
                    .iter()
                    .map(|e| {
                        (
                            e.name.clone(),
                            crate::auth::SecretString::new(e.value.as_str()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Arc::new(crate::transport::cdp::CdpAuthSeed {
            pin: jar.pin().clone(),
            cookies: jar.cdp_cookies_for_origin(&authorized_origin, now),
            authorized_origin,
            local_storage,
        }))
    } else {
        None
    };
    let allow_local_targets = auth_seed
        .as_deref()
        .is_some_and(|seed| seed.pin.is_localhost());
    let opts = CdpRenderOptions {
        wait_for_selector: wait_for_selector.map(|s| s.to_string()),
        max_response_bytes: max_bytes,
        allow_local_targets,
        reveal,
        scroll_steps,
        auth_seed,
    };
    let res = cdp
        .render(url, &opts, ctx.cdp_timeout())
        .await
        .map_err(|err| map_cdp_error(url, err, max_bytes))?;
    let (res, parsed_html) = run_projection(move || {
        let mut parsed_html = None;
        if let Some((block_reason, reason)) =
            detect_interstitial_challenge_with_parsed(&res.html, &mut parsed_html)
        {
            return Err(challenge_error_from_render(
                res.final_url,
                res.status_code,
                block_reason,
                reason,
            ));
        }
        Ok((res, parsed_html))
    })
    .await?;
    classify_cdp_result(ctx, site_key, url, res, parsed_html, escalated).await
}

#[cfg(test)]
pub(super) async fn classify_rendered_result(
    ctx: &dyn Acquisition,
    input: RenderedClassification<'_>,
) -> std::result::Result<AcquiredPage, FetchError> {
    classify_rendered_result_with_parsed(ctx, input, DiagnosticHeaders::default(), None).await
}

struct RenderedDocument {
    strategy: &'static str,
    final_url: String,
    status_code: u16,
    html: String,
    content_type: Option<String>,
    capture_meta: crate::transport::BrowserCaptureMetadata,
    parsed_html: Option<ParsedHtml>,
    escalated: bool,
}

struct ClassifiedRender {
    doc: RenderedDocument,
    outcome: ContentOutcome,
    warning: Option<String>,
}

impl ClassifiedRender {
    fn into_page(self) -> AcquiredPage {
        AcquiredPage {
            body_is_utf8: true,
            content_outcome: self.outcome,
            escalated: self.doc.escalated,
            warning: self.warning,
            parsed: self.doc.parsed_html,
            capture_meta: self.doc.capture_meta,
            ..AcquiredPage::new(
                self.doc.html.into_bytes(),
                self.doc.final_url,
                self.doc.status_code,
                self.doc.content_type,
                self.doc.strategy.to_string(),
                None,
            )
        }
    }
}

struct RenderClassifyPolicy<'a> {
    classify_status: u16,
    requested_url: Option<&'a str>,
    diagnostics: &'a DiagnosticHeaders,
    context_label: &'a str,
    blocked_base: &'a str,
    shell_tail: &'a str,
}

fn html_render_content_type(content_type: Option<String>) -> Option<String> {
    content_type
        .filter(|c| extract::is_html_content_type(Some(c)))
        .or_else(|| Some("text/html".to_string()))
}

/// The address of a PDF that the browser opened in its viewer. The captured page is the viewer's
/// frame, without any of the document, so it must never count as a read of that document.
pub(super) fn opened_pdf_url(err: &FetchError) -> Option<&str> {
    match err {
        FetchError::UnsupportedContentType {
            url,
            reason: crate::fetch::UnsupportedContentReason::PdfViewer,
            ..
        } => Some(url),
        _ => None,
    }
}

/// Whether the browser went on from `page_url` to a PDF at another address.
pub(super) fn opened_pdf_elsewhere(err: &FetchError, page_url: &str) -> bool {
    opened_pdf_url(err).is_some_and(|pdf_url| !same_document(pdf_url, page_url))
}

/// Whether two URLs differ at most in their fragment.
pub(super) fn same_document(left: &str, right: &str) -> bool {
    let without_fragment = |raw: &str| {
        url::Url::parse(raw).ok().map(|mut url| {
            url.set_fragment(None);
            url
        })
    };
    left == right || without_fragment(left).is_some_and(|url| without_fragment(right) == Some(url))
}

fn classify_rendered_document(
    mut doc: RenderedDocument,
    policy: RenderClassifyPolicy<'_>,
) -> std::result::Result<ClassifiedRender, FetchError> {
    if policy.classify_status < 400
        && (extract::is_pdf_content_type(doc.content_type.as_deref())
            || extract::is_pdf_viewer(&doc.html, &mut doc.parsed_html))
    {
        return Err(FetchError::UnsupportedContentType {
            url: doc.final_url,
            content_type: Some("application/pdf".to_string()),
            byte_count: doc.html.len(),
            reason: crate::fetch::UnsupportedContentReason::PdfViewer,
            saved_file: None,
        });
    }
    doc.content_type = html_render_content_type(doc.content_type);
    let cls = classify_rendered_html(
        policy.classify_status,
        policy.requested_url,
        &doc.final_url,
        &doc.html,
        policy.diagnostics,
        &mut doc.parsed_html,
    );
    match cls {
        ResponseClassification::Ok => Ok(ClassifiedRender {
            doc,
            outcome: ContentOutcome::Complete,
            warning: None,
        }),
        ResponseClassification::JavaScriptShell { reason } => Ok(ClassifiedRender {
            doc,
            outcome: ContentOutcome::IncompleteShell,
            warning: Some(format!(
                "JavaScript shell remained unhydrated {} ({reason}); {}",
                policy.context_label, policy.shell_tail
            )),
        }),
        other => {
            let err = super::classification_error_with_labels(
                doc.final_url,
                other,
                policy.diagnostics,
                policy.blocked_base,
                &format!("rate limited {}", policy.context_label),
                doc.status_code == 0,
            )
            .expect("non-ok/shell classification always yields FetchError");
            Err(err)
        }
    }
}

async fn classify_rendered_result_with_parsed(
    ctx: &dyn Acquisition,
    input: RenderedClassification<'_>,
    diagnostics: DiagnosticHeaders,
    parsed_html: Option<ParsedHtml>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let upper = input.strategy.to_ascii_uppercase();
    if input.status_code == 0 {
        return Err(FetchError::Transport(anyhow::anyhow!(
            "{upper} render did not capture an HTTP status code for {}",
            input.final_url
        )));
    }
    let context_label = format!("after {upper} render");
    let blocked_base = format!("site blocked the request {context_label}");
    let requested = input.requested_url.to_owned();
    let classified = run_projection(move || {
        classify_rendered_document(
            RenderedDocument {
                strategy: input.strategy,
                final_url: input.final_url,
                status_code: input.status_code,
                html: input.html,
                content_type: input.content_type,
                capture_meta: input.capture_meta,
                parsed_html,
                escalated: input.escalated,
            },
            RenderClassifyPolicy {
                classify_status: input.status_code,
                requested_url: Some(&requested),
                diagnostics: &diagnostics,
                context_label: &context_label,
                blocked_base: &blocked_base,
                shell_tail: "returning partial rendered HTML",
            },
        )
    })
    .await?;
    if classified.outcome == ContentOutcome::Complete {
        if let (Some(ctx), Some(key)) =
            (ctx.anonymous(), input.site_key.filter(|_| input.escalated))
        {
            ctx.site_cache.record(key, input.strategy);
        }
    }
    Ok(classified.into_page())
}

pub(super) fn format_block_detail(base: &str, diagnostics: &DiagnosticHeaders) -> String {
    let mut detail = base.to_string();
    if let Some(summary) = diagnostics.summary() {
        detail.push_str(&format!(" [{summary}]"));
    }
    if !cfg!(feature = "cronet") {
        detail.push_str(
            "; built without Cronet Chrome TLS (rebuild with --features cronet for Chrome TLS/HTTP2/QUIC)",
        );
    }
    detail
}

pub(in crate::fetch) fn classify_cdp_attach_result(
    expected_origin: Option<&str>,
    res: CdpRenderResult,
) -> std::result::Result<AcquiredPage, FetchError> {
    let mut parsed_html = None;
    if let Some((block_reason, reason)) =
        detect_interstitial_challenge_with_parsed(&res.html, &mut parsed_html)
    {
        return Err(FetchError::Challenge {
            url: res.final_url,
            status: 0,
            block_reason,
            reason,
        });
    }
    classify_rendered_document(
        RenderedDocument {
            strategy: "cdp_attach",
            final_url: res.final_url,
            status_code: 0,
            html: res.html,
            content_type: res.content_type,
            capture_meta: Default::default(),
            parsed_html,
            escalated: false,
        },
        RenderClassifyPolicy {
            classify_status: 200,
            requested_url: expected_origin,
            diagnostics: &res.diagnostics,
            context_label: "in attached CDP page",
            blocked_base: "attached CDP page blocked",
            shell_tail: "returning partial HTML",
        },
    )
    .map(ClassifiedRender::into_page)
}

pub(super) async fn classify_cdp_result(
    ctx: &dyn Acquisition,
    site_key: &str,
    requested_url: &str,
    res: CdpRenderResult,
    parsed_html: Option<ParsedHtml>,
    escalated: bool,
) -> std::result::Result<AcquiredPage, FetchError> {
    classify_rendered_result_with_parsed(
        ctx,
        RenderedClassification {
            site_key: Some(site_key),
            requested_url,
            strategy: "cdp",
            final_url: res.final_url,
            status_code: res.status_code,
            html: res.html,
            content_type: res.content_type,
            capture_meta: res.capture_meta,
            escalated,
        },
        res.diagnostics,
        parsed_html,
    )
    .await
}

fn challenge_error_from_render(
    url: String,
    status_code: u16,
    block_reason: BlockReason,
    reason: String,
) -> FetchError {
    let status = if status_code != 0 { status_code } else { 403 };
    FetchError::Challenge {
        url,
        status,
        block_reason,
        reason,
    }
}

/// Reports whether a browser render error is a verdict about the target (or an unusable
/// request) that must surface as-is instead of falling back to unrendered network content.
pub(in crate::fetch) fn is_non_fallback_render_error(err: &FetchError) -> bool {
    match err {
        FetchError::CdpUnavailable(_)
        | FetchError::Challenge { .. }
        | FetchError::Blocked { .. }
        | FetchError::HttpError { .. }
        | FetchError::ResponseTooLarge { .. } => true,
        FetchError::Transport(inner) => matches!(
            transport_error_kind(inner),
            Some(
                TransportErrorKind::InvalidSelector
                    | TransportErrorKind::RedirectBlocked
                    | TransportErrorKind::TlsCertificate
            )
        ),
        _ => false,
    }
}

pub(in crate::fetch) async fn classify_cef_result(
    ctx: &dyn Acquisition,
    requested_url: &str,
    res: CefRenderResult,
    parsed_html: Option<ParsedHtml>,
    escalated: bool,
) -> std::result::Result<AcquiredPage, FetchError> {
    let cache_custody = res.cache_custody;
    let mut page = classify_rendered_result_with_parsed(
        ctx,
        RenderedClassification {
            site_key: None,
            requested_url,
            strategy: "cef",
            final_url: res.final_url,
            status_code: res.status_code,
            html: res.html,
            content_type: Some("text/html".to_string()),
            capture_meta: res.capture_meta,
            escalated,
        },
        res.diagnostic_headers,
        parsed_html,
    )
    .await?;
    page.cef_custody = Some(cache_custody);
    Ok(page)
}

async fn check_render(
    res: CefRenderResult,
) -> Result<(CefRenderResult, Option<ParsedHtml>), FetchError> {
    // Header proof is immediate, before queueing HTML work or considering
    // the transient-empty retry. A successful parse travels with its page.
    if let Some(challenge) = crate::classify::classify_definitive_challenge_headers(
        res.status_code,
        &res.diagnostic_headers,
    ) {
        return Err(challenge_error_from_render(
            res.final_url,
            res.status_code,
            challenge.block_reason(),
            challenge.to_string(),
        ));
    }
    run_projection(move || {
        let mut parsed = None;
        if let Some((block_reason, reason)) =
            detect_interstitial_challenge_with_parsed(&res.html, &mut parsed)
        {
            return Err(challenge_error_from_render(
                res.final_url,
                res.status_code,
                block_reason,
                reason,
            ));
        }
        Ok((res, parsed))
    })
    .await
}

pub(super) async fn render_cef_checked(
    cef: &CefRenderer,
    url: &str,
    wait_for_selector: Option<&str>,
    reveal: crate::extract::RevealPolicy,
    scroll_steps: usize,
    timeout: Duration,
) -> std::result::Result<(CefRenderResult, Option<ParsedHtml>), FetchError> {
    let deadline = Instant::now() + timeout;
    let opts = CefRenderOptions {
        wait_for_selector: wait_for_selector.map(|s| s.to_string()),
        reveal,
        scroll_steps,
    };

    let remaining = match cef.render(url, &opts, timeout).await {
        Ok(first) => {
            let checked = check_render(first).await?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if is_acceptable_cef_render(&checked.0) || remaining <= Duration::from_secs(2) {
                return Ok(checked);
            }
            remaining
        }
        Err(err) => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if is_non_retryable_cef_error(&err) || remaining <= Duration::from_secs(2) {
                return Err(map_cef_error(url, err));
            }
            remaining
        }
    };
    let retried = cef
        .render(url, &opts, remaining)
        .await
        .map_err(|err| map_cef_error(url, err))?;
    check_render(retried).await
}

pub(in crate::fetch) fn is_non_retryable_cef_error(err: &anyhow::Error) -> bool {
    if crate::transport::cef::cef_startup_failure_kind(err).is_some()
        || err.is::<crate::transport::TruncatedFrameError>()
    {
        return true;
    }
    matches!(
        transport_error_kind(err),
        Some(
            TransportErrorKind::Timeout
                | TransportErrorKind::ProtocolMismatch
                | TransportErrorKind::InvalidSelector
                | TransportErrorKind::Canceled
                | TransportErrorKind::ResponseTooLarge
                | TransportErrorKind::RedirectBlocked
                | TransportErrorKind::ChallengeBlocked
                | TransportErrorKind::TlsCertificate
        )
    )
}

fn map_backend_error(
    url: &str,
    err: anyhow::Error,
    max_response_bytes: usize,
    on_protocol_mismatch: Option<fn(String) -> FetchError>,
) -> FetchError {
    if let Some(challenge) = err.downcast_ref::<crate::transport::ChallengeTransportError>() {
        return FetchError::Challenge {
            url: challenge.url.clone(),
            status: challenge.status,
            block_reason: challenge.block_reason,
            reason: challenge.reason.clone(),
        };
    }
    if let Some(too_large) = err.downcast_ref::<ResponseTooLargeError>() {
        return FetchError::ResponseTooLarge {
            url: url.to_string(),
            limit_bytes: too_large.limit_bytes,
        };
    }
    match transport_error_kind(&err) {
        Some(TransportErrorKind::Timeout) => FetchError::Timeout {
            url: url.to_string(),
            detail: err.to_string(),
        },
        Some(TransportErrorKind::ResponseTooLarge) => FetchError::ResponseTooLarge {
            url: url.to_string(),
            limit_bytes: max_response_bytes,
        },
        Some(TransportErrorKind::ProtocolMismatch) => {
            if let Some(map_fn) = on_protocol_mismatch {
                map_fn(err.to_string())
            } else {
                FetchError::Transport(err)
            }
        }
        _ => FetchError::Transport(err),
    }
}

pub(in crate::fetch) fn map_transport_error(
    url: &str,
    err: anyhow::Error,
    max_response_bytes: usize,
) -> FetchError {
    if err.is::<PublicCaptureDisallowedError>() {
        return FetchError::Transport(err);
    }
    if err.is::<crate::transport::cef::CefProtocolError>() {
        return FetchError::CefUnavailable(err.to_string());
    }
    map_backend_error(url, err, max_response_bytes, None)
}

pub(in crate::fetch) fn map_cef_error(url: &str, err: anyhow::Error) -> FetchError {
    if err.is::<crate::transport::cef::CefSandboxError>() {
        return FetchError::CefUnavailable(err.to_string());
    }
    map_backend_error(
        url,
        err,
        DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES,
        Some(FetchError::CefUnavailable),
    )
}

pub(in crate::fetch) fn map_cdp_error(
    url: &str,
    err: anyhow::Error,
    max_response_bytes: usize,
) -> FetchError {
    map_backend_error(
        url,
        err,
        max_response_bytes,
        Some(FetchError::CdpUnavailable),
    )
}

pub(super) fn is_acceptable_cef_render(res: &CefRenderResult) -> bool {
    !res.html.trim().is_empty() && res.status_code != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::RuntimeConfig;

    #[test]
    fn only_the_viewer_frame_counts_as_a_pdf_viewer() {
        let link = "chrome-extension://mhjfbmdgcfjbbpaeojofohoefgiehjai/pdf_embedder.css";
        let long_url = format!(
            "https://files.example/a.pdf?X-Amz-Signature={}",
            "a".repeat(2000)
        );
        for viewer in [
            format!(
                r#"<html><head><link rel="stylesheet" href="{link}"></head><body> </body></html>"#
            ),
            format!(
                r#"<html><body><embed name="A1" src="about:blank" type="application/pdf" internalid="A1" original-url="{long_url}"></body></html>"#
            ),
        ] {
            assert!(extract::is_pdf_viewer(&viewer, &mut None), "{viewer}");
        }
        for page in [
            format!("<html><body><p>Chromium loads {link}.</p></body></html>"),
            format!(
                r#"<html><head><link href="{link}"></head><body><p>A test page.</p></body></html>"#
            ),
            r#"<html><body><embed src="/report.pdf" type="application/pdf"></body></html>"#.into(),
            r#"<html><body><p>The internalid attribute</p></body></html>"#.into(),
        ] {
            assert!(!extract::is_pdf_viewer(&page, &mut None), "{page}");
        }
    }

    #[test]
    fn a_pdf_is_elsewhere_only_if_more_than_the_fragment_differs() {
        assert!(same_document(
            "https://a.example/x.pdf#page=2",
            "https://a.example/x.pdf"
        ));
        assert!(!same_document(
            "https://a.example/x.pdf?v=2",
            "https://a.example/x.pdf"
        ));
    }

    #[tokio::test]
    async fn navigated_cdp_preserves_diagnostic_headers_for_waf_403_and_retry_after_429() {
        let state = crate::evidence::tests::StateDirectory::new();
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap();

        let mut waf_headers = DiagnosticHeaders::default();
        waf_headers.capture_header("CF-Ray", "90123abc-SJC");
        let waf_res = CdpRenderResult {
            html: "<html><body><h1>403 Forbidden</h1></body></html>".into(),
            final_url: "https://protected.example.com/article".into(),
            status_code: 403,
            content_type: Some("text/html".into()),
            link_header: None,
            diagnostics: waf_headers,
            capture_meta: Default::default(),
        };
        let waf_err = classify_cdp_result(
            &ctx,
            "protected.example.com",
            "https://protected.example.com/article",
            waf_res,
            None,
            false,
        )
        .await
        .err()
        .expect("403 with CF-Ray must classify as EdgeWafBlock");
        match waf_err {
            FetchError::Blocked {
                status: 403,
                reason: BlockReason::EdgeWafBlock,
                detail,
                ..
            } => {
                assert!(
                    detail.contains("cf-ray=90123abc-SJC"),
                    "expected cf-ray in detail, got: {detail}"
                );
            }
            other => panic!("expected Blocked(403, EdgeWafBlock), got {other:?}"),
        }

        let mut rl_headers = DiagnosticHeaders::default();
        rl_headers.capture_header("Retry-After", "60");
        let rl_res = CdpRenderResult {
            html: "<html><body><h1>Too Many Requests</h1></body></html>".into(),
            final_url: "https://api.example.com/feed".into(),
            status_code: 429,
            content_type: Some("text/html".into()),
            link_header: None,
            diagnostics: rl_headers,
            capture_meta: Default::default(),
        };
        let rl_err = classify_cdp_result(
            &ctx,
            "api.example.com",
            "https://api.example.com/feed",
            rl_res,
            None,
            false,
        )
        .await
        .err()
        .expect("429 with Retry-After must classify as RateLimited");
        match rl_err {
            FetchError::Blocked {
                status: 429,
                reason: BlockReason::RateLimited,
                detail,
                ..
            } => {
                assert!(
                    detail.contains("Retry-After: 60s") && detail.contains("retry-after=60"),
                    "expected Retry-After interval in detail, got: {detail}"
                );
            }
            other => panic!("expected Blocked(429, RateLimited), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn cdp_escalation_preserves_classified_429_rate_limit_over_initial_403() {
        use crate::fetch::{fetch_document, FetchOptions};
        use crate::policy::RenderMode;
        use crate::transport::cdp::ws::{accept_server_with_headers, WsMessage};
        use serde_json::json;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. Local HTTP origin returning 403 Forbidden (triggering `--render auto --prefer-cdp` escalation).
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_server = tokio::spawn(async move {
            let body = "<html><body><h1>403 Forbidden</h1><p>Access denied</p></body></html>";
            while let Ok((mut stream, _)) = http_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let resp = format!(
                        "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        // 2. Mock CDP browser observing HTTP 429 + Retry-After: 60.
        let cdp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdp_addr = cdp_listener.local_addr().unwrap();
        let target_url = format!("http://{http_addr}/protected");
        let target_url_bg = target_url.clone();
        let cdp_server = tokio::spawn(async move {
            while let Ok((stream, _)) = cdp_listener.accept().await {
                let target_url = target_url_bg.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = accept_server_with_headers(stream, |_, _| Ok(())).await else {
                        return;
                    };
                    while let Ok(Some(msg)) = ws.recv().await {
                        match msg {
                            WsMessage::Text(text) => {
                                let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
                                else {
                                    continue;
                                };
                                let id = val["id"].as_i64().unwrap_or(0);
                                let method = val["method"].as_str().unwrap_or("");
                                let sid = val["sessionId"].as_str();
                                let reply = |result: serde_json::Value| {
                                    let mut obj = json!({ "id": id, "result": result });
                                    if let Some(s) = sid {
                                        obj["sessionId"] = json!(s);
                                    }
                                    WsMessage::Text(obj.to_string())
                                };
                                let event = |name: &str, params: serde_json::Value| {
                                    let mut obj = json!({ "method": name, "params": params });
                                    if let Some(s) = sid {
                                        obj["sessionId"] = json!(s);
                                    }
                                    WsMessage::Text(obj.to_string())
                                };
                                let messages = match method {
                                    "Target.createTarget" => {
                                        vec![reply(json!({ "targetId": "t-429" }))]
                                    }
                                    "Target.attachToTarget" => {
                                        vec![reply(json!({ "sessionId": "s-429" }))]
                                    }
                                    "Target.closeTarget" | "Page.enable" | "Network.enable"
                                    | "Fetch.enable" => vec![reply(json!({}))],
                                    "Page.getFrameTree" => vec![reply(
                                        json!({ "frameTree": { "frame": { "id": "mf-429" } } }),
                                    )],
                                    "Page.navigate" => vec![
                                        event(
                                            "Network.responseReceived",
                                            json!({
                                                "requestId": "req-429",
                                                "frameId": "mf-429",
                                                "type": "Document",
                                                "response": {
                                                    "url": target_url,
                                                    "status": 429,
                                                    "mimeType": "text/html",
                                                    "headers": {
                                                        "Content-Type": "text/html; charset=utf-8",
                                                        "Retry-After": "60"
                                                    }
                                                }
                                            }),
                                        ),
                                        reply(
                                            json!({ "frameId": "mf-429", "loaderId": "req-429" }),
                                        ),
                                        event("Page.loadEventFired", json!({})),
                                    ],
                                    "Kitesurf.getPageState" => vec![reply(json!({ "seq": 1 }))],
                                    "DOM.getDocument" => {
                                        vec![reply(json!({ "root": { "nodeId": 1 } }))]
                                    }
                                    "DOM.getOuterHTML" => vec![reply(json!({
                                        "outerHTML": "<html><body><h1>Too Many Requests</h1></body></html>"
                                    }))],
                                    _ => vec![reply(json!({}))],
                                };
                                for out in messages {
                                    if ws.send(out).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            WsMessage::Close => {
                                let _ = ws.send(WsMessage::Close).await;
                                break;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let state = crate::evidence::tests::StateDirectory::new();
        let cdp_url = format!("ws://{cdp_addr}/devtools/browser");
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            cdp_url: Some(cdp_url.clone()),
            prefer_cdp: true,
            timeout: Duration::from_secs(10),
            cdp_timeout: Duration::from_secs(10),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap();

        // Direct check: `try_cdp_escalation` returns `Completed(Err(Blocked(429, RateLimited)))`, NOT `RenderFailed`.
        let cdp = CdpRenderer::new(cdp_url, state.path().to_path_buf(), None);
        let outcome = try_cdp_escalation(&ctx, &cdp, "127.0.0.1", &target_url, None).await;
        match outcome {
            RendererEscalation::Completed(res) => match *res {
                Err(FetchError::Blocked {
                    status: 429,
                    reason: BlockReason::RateLimited,
                    detail,
                    ..
                }) => {
                    assert!(
                        detail.contains("Retry-After: 60s") && detail.contains("retry-after=60"),
                        "expected Retry-After interval preserved, got: {detail}"
                    );
                }
                Ok(_) => panic!("expected Completed(Err(Blocked 429 RateLimited)), got Ok(page)"),
                Err(other) => {
                    panic!("expected Completed(Err(Blocked 429 RateLimited)), got Err({other:?})")
                }
            },
            RendererEscalation::RenderFailed(err) => {
                panic!("classified 429 must return Completed, not RenderFailed({err:?})")
            }
            RendererEscalation::Unavailable(err) => {
                panic!("unexpected Unavailable({err:?})")
            }
        }

        // End-to-end check: initial HTTP 403 + `--render auto --prefer-cdp` preserves CDP 429 + Retry-After.
        let err = fetch_document(
            &ctx,
            &target_url,
            &FetchOptions {
                render: RenderMode::Auto,
                ..Default::default()
            },
        )
        .await
        .expect_err("CDP 429 after HTTP 403 escalation must surface as 429 RateLimited");
        match err {
            FetchError::Blocked {
                status: 429,
                reason: BlockReason::RateLimited,
                detail,
                ..
            } => {
                assert!(
                    detail.contains("Retry-After: 60s") && detail.contains("retry-after=60"),
                    "expected Retry-After interval in end-to-end error, got: {detail}"
                );
            }
            other => panic!("expected Blocked(429, RateLimited), got {other:?}"),
        }

        cdp_server.abort();
        http_server.abort();
    }

    #[tokio::test]
    async fn cef_http_202_aws_waf_header_challenge_with_clean_or_empty_html_exits_2_without_retry()
    {
        let state = crate::evidence::tests::StateDirectory::new();
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap();

        let mut waf_headers = DiagnosticHeaders::default();
        waf_headers.capture_header("x-amzn-waf-action", "challenge");

        // Clean HTML with HTTP 202 + x-amzn-waf-action: challenge must classify as Challenge (exit 2).
        let err = classify_cef_result(
            &ctx,
            "https://example.com/protected",
            CefRenderResult {
                html: "<html><body><main><p>Normal looking page text.</p></main></body></html>"
                    .to_string(),
                final_url: "https://example.com/protected".to_string(),
                status_code: 202,
                capture_meta: Default::default(),
                diagnostic_headers: waf_headers.clone(),
                cache_custody: Default::default(),
            },
            None,
            true,
        )
        .await
        .err()
        .expect("HTTP 202 + AWS WAF challenge header must fail as Challenge");
        assert_eq!(err.exit_code(), 2, "expected exit code 2, got {err:?}");
        assert!(matches!(
            err,
            FetchError::Challenge {
                status: 202,
                block_reason: BlockReason::BotChallenge,
                ..
            }
        ));

        // Even with empty HTML (which would normally trigger a CEF retry), header challenge
        // must terminate immediately after 1 renderer invocation.
        #[cfg(unix)]
        {
            let count_file = state.path().join("cef-calls.log");
            let cef_dir = state.path().join("cef");
            std::fs::create_dir_all(&cef_dir).unwrap();
            let mock_bin = cef_dir.join("pleb-renderer");
            let platform = crate::transport::cef::expected_platform_sandbox();
            let script = format!(
                r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys
sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v2", "lifecycle_capability": "lifecycle-v2", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()
for raw in sys.stdin:
    req = json.loads(raw)
    with open({count_file:?}, "a") as f:
        f.write("1\n")
    hdr = {{"status_code": 202, "final_url": req["url"], "html_bytes": 0, "error": None, "diagnostic_headers": {{"waf_action": "aws-waf:challenge"}}}}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
"#,
                platform = platform,
                count_file = count_file.display().to_string(),
            );
            std::fs::write(&mock_bin, script).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            let renderer = CefRenderer::new_direct(state.path().to_path_buf(), None, false);
            let err = render_cef_checked(
                &renderer,
                "https://example.com/empty-waf",
                None,
                crate::extract::RevealPolicy::None,
                0,
                Duration::from_secs(10),
            )
            .await
            .err()
            .expect("empty 202 AWS WAF challenge must return Challenge immediately");
            assert_eq!(err.exit_code(), 2);
            assert!(matches!(err, FetchError::Challenge { status: 202, .. }));
            let calls = std::fs::read_to_string(&count_file).unwrap_or_default();
            assert_eq!(
                calls.lines().count(),
                1,
                "must not retry CEF on header challenge"
            );
        }
    }

    #[tokio::test]
    async fn cef_oversized_error_with_definitive_challenge_headers_exits_2_without_retry() {
        #[cfg(unix)]
        {
            let state = crate::evidence::tests::StateDirectory::new();
            let count_file = state.path().join("cef-calls.log");
            let cef_dir = state.path().join("cef");
            std::fs::create_dir_all(&cef_dir).unwrap();
            let mock_bin = cef_dir.join("pleb-renderer");
            let platform = crate::transport::cef::expected_platform_sandbox();
            let script = format!(
                r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys
sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v2", "lifecycle_capability": "lifecycle-v2", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()
for raw in sys.stdin:
    req = json.loads(raw)
    with open({count_file:?}, "a") as f:
        f.write("1\n")
    hdr = {{
        "status_code": 403,
        "final_url": req["url"],
        "html_bytes": 0,
        "error": "rendered HTML exceeded 64 MiB limit",
        "error_kind": "response_too_large",
        "diagnostic_headers": {{"cf_mitigated": "challenge"}},
    }}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
"#,
                platform = platform,
                count_file = count_file.display().to_string(),
            );
            std::fs::write(&mock_bin, script).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

            let renderer = CefRenderer::new_direct(state.path().to_path_buf(), None, false);
            let err = render_cef_checked(
                &renderer,
                "https://example.com/oversized-challenge",
                None,
                crate::extract::RevealPolicy::None,
                0,
                Duration::from_secs(10),
            )
            .await
            .err()
            .expect("oversized 403 cf-mitigated error must classify as Challenge");
            assert_eq!(err.exit_code(), 2, "expected exit code 2, got {err:?}");
            assert!(matches!(
                err,
                FetchError::Challenge {
                    status: 403,
                    block_reason: BlockReason::CloudflareChallenge,
                    ..
                }
            ));
            let calls = std::fs::read_to_string(&count_file).unwrap_or_default();
            assert_eq!(
                calls.lines().count(),
                1,
                "must not retry CEF on oversized challenge error"
            );
        }
    }

    #[tokio::test]
    async fn tls_certificate_errors_never_retry_or_escalate_to_cef() {
        use crate::fetch::{
            acquire::{
                acquire_page, is_terminal_acquisition_error, AcquireRequest, AcquisitionMode,
            },
            fetch_error_advice, fetch_error_hint_for, fetch_error_kind, RenderMode, SourceMode,
            TLS_CERTIFICATE_HINT,
        };
        use crate::transport::{TransportError, TransportErrorKind};
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Typed terminal/non-retryable/non-fallback guards ignore retryable flag & message text.
        let synthetic: anyhow::Error =
            TransportError::new(TransportErrorKind::TlsCertificate, "opaque-cert-failure")
                .with_retryable(true)
                .into();
        assert!(is_terminal_acquisition_error(&synthetic, false));
        assert!(is_terminal_acquisition_error(&synthetic, true));
        assert!(is_non_retryable_cef_error(&synthetic));
        let mapped = map_transport_error("https://127.0.0.1/doc", synthetic, 65536);
        assert!(is_non_fallback_render_error(&mapped));
        assert_eq!(mapped.exit_code(), 1);
        assert_eq!(mapped.kind(), "transport");
        assert_eq!(fetch_error_kind(&mapped), "tls_certificate");
        assert_eq!(
            fetch_error_hint_for(&mapped, false, crate::surface::Surface::CliFetch),
            Some(TLS_CERTIFICATE_HINT)
        );
        assert_eq!(
            fetch_error_hint_for(&mapped, false, crate::surface::Surface::McpFetch),
            Some(TLS_CERTIFICATE_HINT)
        );
        assert_eq!(
            fetch_error_advice(&mapped, false, crate::surface::Surface::CliFetch),
            TLS_CERTIFICATE_HINT
        );
        assert!(TLS_CERTIFICATE_HINT.contains(
            "TLS certificate validation failed; origin may omit an intermediate CA certificate"
        ));

        // 2. End-to-end acquire_page against a self-signed loopback TLS server with a mock CEF
        //    renderer available: exactly 1 TLS handshake attempt, 0 HTTP/1.1 retries, 0 CEF calls.
        #[cfg(unix)]
        {
            let state = crate::evidence::tests::StateDirectory::new();
            let mock_bin = state.path().join("mock-pleb-renderer");
            let count_file = state.path().join("cef-calls.txt");
            let platform = if cfg!(target_os = "macos") {
                "macos-seatbelt"
            } else {
                "linux-seccomp"
            };
            let script = format!(
                r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys
with open({count_file:?}, "a") as f:
    f.write("spawn\n")
sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v2", "lifecycle_capability": "lifecycle-v2", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()
for raw in sys.stdin:
    req = json.loads(raw)
    with open({count_file:?}, "a") as f:
        f.write("render\n")
    sys.stdout.write(json.dumps({{"status_code": 200, "final_url": req["url"], "html_bytes": 0, "error": None, "error_kind": None}}) + "\n")
    sys.stdout.flush()
"#,
                platform = platform,
                count_file = count_file.display().to_string(),
            );
            std::fs::write(&mock_bin, script).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

            let ctx = RuntimeContext::new(RuntimeConfig {
                state_dir: state.path().to_path_buf(),
                cef_renderer_executable: Some(mock_bin),
                use_daemon: false,
                no_web_bot_auth: true,
                timeout: Duration::from_secs(5),
                ..Default::default()
            })
            .unwrap();
            assert!(ctx.cef.is_available());

            let (cert, key) =
                crate::transport::tls_test_certs::make_self_signed_leaf(&[127, 0, 0, 1]);
            let acceptor = crate::transport::tls_test_certs::acceptor(vec![cert], key);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_c = Arc::clone(&attempts);
            let server = tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    attempts_c.fetch_add(1, Ordering::SeqCst);
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let _ = acceptor.accept(tcp).await;
                    });
                }
            });

            let url = url::Url::parse(&format!("https://{addr}/doc")).unwrap();
            let err = acquire_page(
                &ctx,
                AcquireRequest {
                    override_client: None,
                    parsed: &url,
                    render_mode: RenderMode::Auto,
                    source_mode: SourceMode::Literal,
                    wait_for_selector: None,
                    respect_robots: false,
                    reveal: crate::extract::RevealPolicy::None,
                    scroll_steps: 0,
                    no_cache: true,
                    public_only: false,
                    authorized_origin: None,
                    collect_links: false,
                    expected_sha256: None,
                    mode: AcquisitionMode::Standard,
                    disable_structured_api: false,
                    save_unsupported: false,
                },
                None,
            )
            .await
            .err()
            .expect("self-signed HTTPS origin must fail closed");
            assert_eq!(err.exit_code(), 1);
            assert_eq!(fetch_error_kind(&err), "tls_certificate");
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
            assert!(
                !count_file.exists(),
                "CEF renderer must never be spawned or invoked on TLS certificate failure"
            );
            server.abort();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn w1a_find_miss_hydration_guard_and_reactive_skeleton_escalation() {
        use crate::fetch::{fetch_navigated_with_links, ContentOutcome, FetchOptions, RenderMode};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let hero = "Compare plans and review billing FAQ details. ".repeat(20);
        let init_blob = "a".repeat(12_000);
        let hydration_html = format!(
            "<html><head><title>Pricing</title></head><body><h1>Plans</h1><p>{hero}</p>\
             <script>window.initData = {{\"plans\":\"{init_blob}\"}};</script>\
             <script src=\"/app.js\"></script></body></html>"
        );
        let analytics_html = format!(
            "<html><head><title>Support</title></head><body><main><h1>FAQ</h1><p>{hero}</p></main>\
             <script>(function(){{'use strict';var CONFIG = \"{init_blob}\";}})();</script>\
             <script>window.__KB_DATA__ = {{\"endpoint\":\"/gql\"}};</script></body></html>"
        );
        let alpine_html = format!(
            "<html><head><title>Military Plans</title></head><body><main><h1>Military Plans</h1><p>{hero}</p>\
             <span x-text=\"plan.name\"></span><span x-text=\"plan.price\"></span>\
             <span x-text=\"plan.promo\"></span><span x-text=\"plan.note\"></span>\
             </main><script src=\"/alpine.js\"></script></body></html>"
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (h_body, a_body, al_body) = (hydration_html, analytics_html, alpine_html);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let (h, a, al) = (h_body.clone(), a_body.clone(), al_body.clone());
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = match path {
                        "/pricing" => h,
                        "/support" => a,
                        "/military" => al,
                        _ => "not found".to_string(),
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                });
            }
        });

        let state = crate::evidence::tests::StateDirectory::new();
        let mock_bin = state.path().join("mock-pleb-renderer");
        let count_file = state.path().join("cef-calls.txt");
        let platform = crate::transport::cef::expected_platform_sandbox();
        let rendered_html = "<html><head><title>Rendered</title></head><body><main><h1>Plans</h1><p>Team seat price is 127.50 per month and military plan is 200 per month.</p></main></body></html>";
        let script = format!(
            r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys
sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v2", "lifecycle_capability": "lifecycle-v2", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()
html = {rendered_html:?}.encode("utf-8")
for raw in sys.stdin:
    req = json.loads(raw)
    with open({count_file:?}, "a") as f:
        f.write(req["url"] + "\n")
    sys.stdout.write(json.dumps({{"status_code": 200, "final_url": req["url"], "html_bytes": len(html), "error": None, "error_kind": None}}) + "\n")
    sys.stdout.flush()
    sys.stdout.buffer.write(html)
    sys.stdout.buffer.flush()
"#,
            platform = platform,
            rendered_html = rendered_html,
            count_file = count_file.display().to_string(),
        );
        std::fs::write(&mock_bin, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let ctx_cef = RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            cef_renderer_executable: Some(mock_bin),
            use_daemon: false,
            no_web_bot_auth: true,
            timeout: Duration::from_secs(5),
            ..Default::default()
        })
        .unwrap();
        let state_no_cef = crate::evidence::tests::StateDirectory::new();
        let ctx_no_cef = RuntimeContext::new(RuntimeConfig {
            state_dir: state_no_cef.path().to_path_buf(),
            use_daemon: false,
            no_web_bot_auth: true,
            timeout: Duration::from_secs(5),
            ..Default::default()
        })
        .unwrap();
        assert!(ctx_cef.cef.is_available());
        assert!(!ctx_no_cef.cef.is_available());

        // 1. Non-find fetch on Airtable-like hydration HTML stays Complete with 0 CEF calls.
        let mut opts_plain = FetchOptions {
            render: RenderMode::Auto,
            no_cache: true,
            ..Default::default()
        };
        let plain = fetch_navigated_with_links(
            &ctx_cef,
            &format!("http://{addr}/pricing"),
            &opts_plain,
            Instant::now(),
            crate::fetch::NavigationRequest::None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(plain.output.content_outcome, ContentOutcome::Complete);
        assert!(!plain.output.is_browser_rendered());
        assert!(!count_file.exists());

        // 2. --find miss on static analytics/FAQ doc stays certified_absent=true with 0 CEF calls.
        opts_plain.extract.find = crate::extract::FindTerms::new(["127.50".to_string()]);
        let faq = fetch_navigated_with_links(
            &ctx_cef,
            &format!("http://{addr}/support"),
            &opts_plain,
            Instant::now(),
            crate::fetch::NavigationRequest::None,
            None,
        )
        .await
        .unwrap();
        let faq_fr = faq.output.find_result.as_ref().unwrap();
        assert!(faq_fr.complete);
        assert!(faq_fr.certified_absent);
        assert!(!count_file.exists());

        // 3. --find miss on Airtable-like HTML with NO CEF withholds certified_absent + warns.
        let unrendered = fetch_navigated_with_links(
            &ctx_no_cef,
            &format!("http://{addr}/pricing"),
            &opts_plain,
            Instant::now(),
            crate::fetch::NavigationRequest::None,
            None,
        )
        .await
        .unwrap();
        let fr = unrendered.output.find_result.as_ref().unwrap();
        assert!(!fr.complete);
        assert!(!fr.certified_absent);
        assert!(fr
            .terms
            .iter()
            .all(|t| t.caution.is_none() && !t.certified_absent));
        assert!(unrendered
            .output
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("render=\"cef\"") && w.contains("--render cef")));

        // 4. --find miss on Airtable-like HTML WITH CEF auto-escalates and finds 127.50.
        let escalated = fetch_navigated_with_links(
            &ctx_cef,
            &format!("http://{addr}/pricing"),
            &opts_plain,
            Instant::now(),
            crate::fetch::NavigationRequest::None,
            None,
        )
        .await
        .unwrap();
        assert!(escalated.output.is_browser_rendered());
        assert!(escalated.output.escalated);
        assert_eq!(
            escalated.output.find_result.as_ref().unwrap().total_matches,
            1
        );

        // 5. Empty x-text skeleton (zero aria-busy, military-discount-plans class) auto-escalates.
        let opts_mil = FetchOptions {
            render: RenderMode::Auto,
            no_cache: true,
            ..Default::default()
        };
        let mil = fetch_navigated_with_links(
            &ctx_cef,
            &format!("http://{addr}/military"),
            &opts_mil,
            Instant::now(),
            crate::fetch::NavigationRequest::None,
            None,
        )
        .await
        .unwrap();
        assert!(mil.output.is_browser_rendered());
        assert!(mil.output.escalated);
        assert!(mil.output.content.contains("military plan is 200"));

        let cef_calls = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(cef_calls.lines().count(), 2);
        server.abort();
    }
}
