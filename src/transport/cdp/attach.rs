use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

use super::session::{
    EmptyReply, FrameNavigatedParams, FrameStartedLoadingParams, FrameTreeFrame, FrameTreeReply,
    GetDocumentReply, NavigatedWithinDocumentParams, OuterHtmlReply, QuerySelectorReply,
    RpcCallOutcome, RpcEnvelope, RpcHeader, RpcRequest,
};
use super::ws::{MaybeTlsStream, WsMessage, WsStream};
use super::{
    cdp_err, format_bounded_axtree_outcome, ingest_webmcp_tools_added, is_ip_self_ssrf,
    map_ws_error, origin_tuple, parse_event_params, remove_webmcp_tools, rpc_failure_err,
    validate_target_url, CdpRenderOptions, CdpRenderResult, WaitForSelectorOutcome,
    CDP_ERR_METHOD_NOT_FOUND, CDP_ERR_SERVER_ERROR, EARLY_GATE_RECHECK_INTERVAL, MAX_EVENT_BYTES,
    MAX_HTML_BYTES, MAX_UNSOLICITED_EVENTS, SELECTOR_POLL_INTERVAL, TEARDOWN_GRACE,
};
use crate::extract::{WebMcpToolDescriptor, WebMcpToolSource};
use crate::transport::reveal::BrowserCaptureMetadata;
use crate::transport::{DiagnosticHeaders, ResponseTooLargeError, TransportErrorKind};

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachedDocumentBinding {
    frame_id: String,
    loader_id: String,
    url: String,
    origin: (String, String, u16),
    security_origin: Option<String>,
    mime_type: Option<String>,
}

pub(super) struct PassiveAttachSession {
    ws: WsStream<MaybeTlsStream>,
    deadline: Instant,
    cdp_url: Url,
    cdp_peer_ip: IpAddr,
    cdp_port: u16,
    expected_origin: Option<Url>,
    next_id: i64,
    unsolicited_events: usize,
    unsolicited_event_bytes: usize,
    ws_broken: bool,
    binding: Option<AttachedDocumentBinding>,
    document_invalidated: bool,
    invalidation_reason: Option<String>,
    cdp_tools: Vec<WebMcpToolDescriptor>,
}

impl PassiveAttachSession {
    pub(super) fn new(
        ws: WsStream<MaybeTlsStream>,
        deadline: Instant,
        cdp_url: Url,
        cdp_peer_ip: IpAddr,
        cdp_port: u16,
        expected_origin: Option<Url>,
    ) -> Self {
        Self {
            ws,
            deadline,
            cdp_url,
            cdp_peer_ip,
            cdp_port,
            expected_origin,
            next_id: 1,
            unsolicited_events: 0,
            unsolicited_event_bytes: 0,
            ws_broken: false,
            binding: None,
            document_invalidated: false,
            invalidation_reason: None,
            cdp_tools: Vec::new(),
        }
    }

    fn is_allowed_method(method: &str) -> bool {
        matches!(
            method,
            "Page.enable"
                | "Page.getFrameTree"
                | "DOM.enable"
                | "DOM.getDocument"
                | "DOM.querySelector"
                | "DOM.getOuterHTML"
                | "Accessibility.getFullAXTree"
                | "WebMCP.enable"
        )
    }

    async fn call_typed<P: Serialize, R: for<'de> Deserialize<'de>>(
        &mut self,
        method: &str,
        params: P,
    ) -> Result<RpcCallOutcome<R>> {
        debug_assert!(Self::is_allowed_method(method));
        if !Self::is_allowed_method(method) {
            return Err(cdp_err(
                TransportErrorKind::ProtocolMismatch,
                format!("forbidden outbound CDP method in passive attach: {method}"),
            ));
        }

        let id = self.next_id;
        self.next_id += 1;
        let req = RpcRequest {
            id,
            method,
            params,
            session_id: None,
        };
        let encoded = serde_json::to_string(&req).map_err(|e| {
            cdp_err(
                TransportErrorKind::ProtocolMismatch,
                format!("failed to serialize CDP request {method}: {e}"),
            )
        })?;
        if Instant::now() >= self.deadline {
            return Err(cdp_err(
                TransportErrorKind::Timeout,
                format!("CDP passive attach send timed out for {method}"),
            ));
        }
        match tokio::time::timeout_at(self.deadline, self.ws.send_text(&encoded)).await {
            Ok(Ok(())) => {}
            Ok(Err(ws_err)) => {
                self.ws_broken = true;
                return Err(map_ws_error(ws_err, "attached-cdp-page"));
            }
            Err(_) => {
                return Err(cdp_err(
                    TransportErrorKind::Timeout,
                    format!("CDP passive attach send timed out for {method}"),
                ));
            }
        }

        let text = self.read_until_reply(id, self.deadline).await?;
        let envelope: RpcEnvelope<R> = serde_json::from_str(&text).map_err(|e| {
            cdp_err(
                TransportErrorKind::ProtocolMismatch,
                format!("malformed CDP reply for {method}: {e}"),
            )
        })?;
        if let Some(rpc_err) = envelope.error {
            return Ok(RpcCallOutcome::RpcErr(rpc_err));
        }
        let result = envelope.result.ok_or_else(|| {
            cdp_err(
                TransportErrorKind::ProtocolMismatch,
                format!("CDP reply for {method} missing result payload"),
            )
        })?;
        Ok(RpcCallOutcome::Ok(result))
    }

    async fn call_required<P: Serialize, R: for<'de> Deserialize<'de>>(
        &mut self,
        method: &str,
        params: P,
    ) -> Result<R> {
        match self.call_typed(method, params).await? {
            RpcCallOutcome::Ok(r) => Ok(r),
            RpcCallOutcome::RpcErr(err) => Err(rpc_failure_err(
                &format!("CDP {method}"),
                &err,
                TransportErrorKind::LoadError,
            )),
        }
    }

    async fn call_best_effort<P: Serialize>(&mut self, method: &str, params: P) -> Result<bool> {
        match self
            .call_typed::<_, serde_json::Value>(method, params)
            .await?
        {
            RpcCallOutcome::Ok(_) => Ok(true),
            RpcCallOutcome::RpcErr(err) => {
                if err.code != CDP_ERR_METHOD_NOT_FOUND {
                    crate::log::debug!(
                        "passive CDP best-effort method {method} returned error ({}): {}",
                        err.code,
                        err.message
                    );
                }
                Ok(false)
            }
        }
    }

    fn invalidate(&mut self, reason: impl Into<String>) {
        if !self.document_invalidated {
            self.document_invalidated = true;
            self.invalidation_reason = Some(reason.into());
        }
    }

    fn check_not_invalidated(&self) -> Result<()> {
        if self.document_invalidated {
            return Err(cdp_err(
                TransportErrorKind::LoadError,
                self.invalidation_reason
                    .as_deref()
                    .unwrap_or("attached CDP page navigated during capture"),
            ));
        }
        Ok(())
    }

    fn account_unsolicited(&mut self, byte_len: usize) -> Result<()> {
        self.unsolicited_events = self.unsolicited_events.saturating_add(1);
        self.unsolicited_event_bytes = self.unsolicited_event_bytes.saturating_add(byte_len);
        if self.unsolicited_events > MAX_UNSOLICITED_EVENTS
            || self.unsolicited_event_bytes > MAX_EVENT_BYTES
        {
            return Err(cdp_err(
                TransportErrorKind::ResponseTooLarge,
                "CDP event stream exceeded safety bounds",
            ));
        }
        Ok(())
    }

    async fn read_until_reply(&mut self, awaited_id: i64, deadline: Instant) -> Result<String> {
        loop {
            if let Some(matched) = self.poll_ws_step(Some(awaited_id), deadline, false).await? {
                return Ok(matched);
            }
        }
    }

    async fn pump_until(&mut self, stop_at: Instant) -> Result<()> {
        let target_deadline = self.deadline.min(stop_at);
        loop {
            self.check_not_invalidated()?;
            if Instant::now() >= target_deadline {
                return Ok(());
            }
            match self.poll_ws_step(None, target_deadline, true).await? {
                Some(_) => {}
                None => return Ok(()),
            }
        }
    }

    async fn poll_ws_step(
        &mut self,
        awaited_id: Option<i64>,
        deadline: Instant,
        allow_slice_timeout: bool,
    ) -> Result<Option<String>> {
        self.check_not_invalidated()?;
        if Instant::now() >= deadline {
            if allow_slice_timeout && Instant::now() < self.deadline {
                return Ok(None);
            }
            return Err(cdp_err(
                TransportErrorKind::Timeout,
                "CDP passive attach timed out",
            ));
        }
        match tokio::time::timeout_at(deadline, self.ws.recv()).await {
            Ok(Ok(Some(msg))) => self.process_ws_message(msg, awaited_id),
            Ok(Err(ws_err)) => {
                self.ws_broken = true;
                Err(map_ws_error(ws_err, "attached-cdp-page"))
            }
            Ok(Ok(None)) => {
                self.ws_broken = true;
                Err(cdp_err(
                    TransportErrorKind::Network,
                    "CDP WebSocket closed before passive capture completed",
                ))
            }
            Err(_) => {
                if allow_slice_timeout && Instant::now() < self.deadline {
                    Ok(None)
                } else {
                    Err(cdp_err(
                        TransportErrorKind::Timeout,
                        "CDP passive attach timed out",
                    ))
                }
            }
        }
    }

    fn process_ws_message(
        &mut self,
        msg: WsMessage,
        awaited_id: Option<i64>,
    ) -> Result<Option<String>> {
        match msg {
            WsMessage::Text(text) => {
                let raw = text.as_str();
                let header: RpcHeader = serde_json::from_str(raw).map_err(|e| {
                    cdp_err(
                        TransportErrorKind::ProtocolMismatch,
                        format!("malformed JSON from CDP endpoint: {e}"),
                    )
                })?;

                if let Some(msg_id) = header.id {
                    if awaited_id == Some(msg_id) {
                        return Ok(Some(raw.to_string()));
                    }
                    return Ok(None);
                }

                self.account_unsolicited(raw.len())?;

                if let Some(method) = header.method.as_deref() {
                    if header.session_id.is_none() {
                        self.handle_passive_event(method, raw);
                        self.check_not_invalidated()?;
                    }
                } else if let Some(err) = header.error {
                    return Err(cdp_err(
                        TransportErrorKind::ProtocolMismatch,
                        format!("CDP error ({}): {}", err.code, err.message),
                    ));
                }
                Ok(None)
            }
            WsMessage::Binary(bin) => {
                self.account_unsolicited(bin.len())?;
                Ok(None)
            }
            WsMessage::Ping(payload) | WsMessage::Pong(payload) => {
                self.account_unsolicited(payload.len())?;
                Ok(None)
            }
            WsMessage::Close => {
                self.ws_broken = true;
                Err(cdp_err(
                    TransportErrorKind::Network,
                    "CDP WebSocket closed by remote endpoint",
                ))
            }
        }
    }

    fn handle_passive_event(&mut self, method: &str, raw: &str) {
        match method {
            "Page.frameNavigated" => {
                if let Some(params) = parse_event_params::<FrameNavigatedParams>(raw) {
                    if self
                        .binding
                        .as_ref()
                        .is_some_and(|b| b.frame_id == params.frame.id)
                    {
                        self.invalidate("attached CDP page navigated during capture");
                    }
                }
            }
            "Page.navigatedWithinDocument" => {
                if let Some(params) = parse_event_params::<NavigatedWithinDocumentParams>(raw) {
                    if self
                        .binding
                        .as_ref()
                        .is_some_and(|b| b.frame_id == params.frame_id && b.url != params.url)
                    {
                        self.invalidate(
                            "attached CDP page navigated within document during capture",
                        );
                    }
                }
            }
            "Page.frameStartedLoading" => {
                if let Some(params) = parse_event_params::<FrameStartedLoadingParams>(raw) {
                    if self
                        .binding
                        .as_ref()
                        .is_some_and(|b| b.frame_id == params.frame_id)
                    {
                        self.invalidate("attached CDP page started loading during capture");
                    }
                }
            }
            "DOM.documentUpdated" => {
                if self.binding.is_some() {
                    self.invalidate("attached CDP document was replaced during capture");
                }
            }
            "WebMCP.toolsAdded" => {
                let main_fid = self.binding.as_ref().map(|b| b.frame_id.as_str());
                ingest_webmcp_tools_added(raw, main_fid, &mut self.cdp_tools);
            }
            "WebMCP.toolsRemoved" => {
                let main_fid = self.binding.as_ref().map(|b| b.frame_id.as_str());
                remove_webmcp_tools(raw, main_fid, &mut self.cdp_tools);
            }
            _ => {}
        }
    }

    fn validate_frame_binding(
        &self,
        frame: &FrameTreeFrame,
        options: &CdpRenderOptions,
    ) -> Result<AttachedDocumentBinding> {
        if frame.id.is_empty() {
            return Err(cdp_err(
                TransportErrorKind::ProtocolMismatch,
                "Page.getFrameTree returned an empty main frame id",
            ));
        }
        if frame.loader_id.is_empty() {
            return Err(cdp_err(
                TransportErrorKind::ProtocolMismatch,
                "Page.getFrameTree returned an empty loaderId; cannot bind attached document identity",
            ));
        }
        if frame
            .unreachable_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
        {
            return Err(cdp_err(
                TransportErrorKind::LoadError,
                "attached CDP page has an unreachableUrl error state",
            ));
        }
        let mime_type = frame
            .mime_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if mime_type
            .as_deref()
            .is_some_and(|m| crate::extract::detect_binary_content(Some(m), &[]).is_some())
        {
            return Err(cdp_err(
                TransportErrorKind::LoadError,
                "attached CDP page has an unsupported binary MIME type",
            ));
        }

        let reconstructed = format!(
            "{}{}",
            frame.url,
            frame.url_fragment.as_deref().unwrap_or("")
        );
        let live_url = validate_target_url(&reconstructed, &self.cdp_url, options)?;
        if is_ip_self_ssrf(&live_url, self.cdp_peer_ip, self.cdp_port) {
            return Err(cdp_err(
                TransportErrorKind::RedirectBlocked,
                "attached CDP page URL resolves to the CDP endpoint (self-SSRF blocked)",
            ));
        }
        let live_origin = origin_tuple(&live_url).ok_or_else(|| {
            cdp_err(
                TransportErrorKind::LoadError,
                "attached CDP page URL lacks a valid origin",
            )
        })?;

        if let Some(ref exp) = self.expected_origin {
            let exp_origin = origin_tuple(exp).ok_or_else(|| {
                cdp_err(
                    TransportErrorKind::LoadError,
                    "expected origin URL lacks a valid origin",
                )
            })?;
            if live_origin != exp_origin {
                return Err(cdp_err(
                    TransportErrorKind::RedirectBlocked,
                    "attached CDP page origin does not match expected URL origin",
                ));
            }
        }

        let sec_origin = frame
            .security_origin
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(ref sec) = sec_origin {
            if sec == "null" {
                return Err(cdp_err(
                    TransportErrorKind::RedirectBlocked,
                    "attached CDP page has an opaque null securityOrigin",
                ));
            }
            let sec_parsed = Url::parse(sec).map_err(|_| {
                cdp_err(
                    TransportErrorKind::RedirectBlocked,
                    "attached CDP page reported an invalid securityOrigin",
                )
            })?;
            let sec_tuple = origin_tuple(&sec_parsed).ok_or_else(|| {
                cdp_err(
                    TransportErrorKind::RedirectBlocked,
                    "attached CDP page reported an incomplete securityOrigin",
                )
            })?;
            if sec_tuple != live_origin {
                return Err(cdp_err(
                    TransportErrorKind::RedirectBlocked,
                    "attached CDP page securityOrigin does not match frame URL origin",
                ));
            }
        }

        Ok(AttachedDocumentBinding {
            frame_id: frame.id.clone(),
            loader_id: frame.loader_id.clone(),
            url: live_url.to_string(),
            origin: live_origin,
            security_origin: sec_origin,
            mime_type,
        })
    }

    async fn verify_binding(
        &mut self,
        expected: &AttachedDocumentBinding,
        options: &CdpRenderOptions,
    ) -> Result<()> {
        self.check_not_invalidated()?;
        let tree: FrameTreeReply = self
            .call_required("Page.getFrameTree", serde_json::json!({}))
            .await?;
        self.check_not_invalidated()?;
        let current = self.validate_frame_binding(&tree.frame_tree.frame, options)?;
        if current.frame_id != expected.frame_id
            || current.loader_id != expected.loader_id
            || current.url != expected.url
            || current.origin != expected.origin
            || current.security_origin != expected.security_origin
        {
            return Err(cdp_err(
                TransportErrorKind::LoadError,
                "attached CDP page identity changed during capture",
            ));
        }
        Ok(())
    }

    async fn read_outer_html(&mut self, max_bytes: usize) -> Result<String> {
        for attempt in 0..2 {
            self.check_not_invalidated()?;
            let doc: GetDocumentReply = self
                .call_required("DOM.getDocument", serde_json::json!({ "depth": 0 }))
                .await?;
            self.check_not_invalidated()?;
            if doc.root.node_id <= 0 {
                if attempt == 0 {
                    continue;
                }
                return Err(cdp_err(
                    TransportErrorKind::ProtocolMismatch,
                    "DOM.getDocument returned nodeId 0",
                ));
            }
            match self
                .call_typed::<_, OuterHtmlReply>(
                    "DOM.getOuterHTML",
                    serde_json::json!({ "nodeId": doc.root.node_id }),
                )
                .await?
            {
                RpcCallOutcome::Ok(reply) => {
                    self.check_not_invalidated()?;
                    if reply.outer_html.len() > max_bytes {
                        return Err(anyhow::Error::new(ResponseTooLargeError {
                            limit_bytes: max_bytes,
                        }));
                    }
                    return Ok(reply.outer_html);
                }
                RpcCallOutcome::RpcErr(err) if err.code == CDP_ERR_SERVER_ERROR && attempt == 0 => {
                    continue;
                }
                RpcCallOutcome::RpcErr(err) => {
                    return Err(rpc_failure_err(
                        "DOM.getOuterHTML",
                        &err,
                        TransportErrorKind::LoadError,
                    ));
                }
            }
        }
        Err(cdp_err(
            TransportErrorKind::LoadError,
            "DOM.getOuterHTML failed after retry",
        ))
    }

    async fn wait_for_selector(
        &mut self,
        selector: &str,
        binding: &AttachedDocumentBinding,
        options: &CdpRenderOptions,
        max_bytes: usize,
    ) -> Result<WaitForSelectorOutcome> {
        let mut last_gate_check = Some(Instant::now());
        loop {
            self.check_not_invalidated()?;
            let doc_reply = self
                .call_typed::<_, GetDocumentReply>(
                    "DOM.getDocument",
                    serde_json::json!({ "depth": 0 }),
                )
                .await?;
            self.check_not_invalidated()?;
            let root_id = match doc_reply {
                RpcCallOutcome::Ok(doc) => doc.root.node_id,
                RpcCallOutcome::RpcErr(err) if err.code == CDP_ERR_SERVER_ERROR => {
                    last_gate_check = None;
                    0
                }
                RpcCallOutcome::RpcErr(err) => {
                    return Err(rpc_failure_err(
                        "DOM.getDocument",
                        &err,
                        TransportErrorKind::LoadError,
                    ));
                }
            };

            if root_id > 0 {
                let query_reply = self
                    .call_typed::<_, QuerySelectorReply>(
                        "DOM.querySelector",
                        serde_json::json!({ "nodeId": root_id, "selector": selector }),
                    )
                    .await?;
                self.check_not_invalidated()?;
                match query_reply {
                    RpcCallOutcome::Ok(res) => {
                        if let Some(err_msg) = res.error.filter(|s| !s.is_empty()) {
                            return Err(cdp_err(
                                TransportErrorKind::InvalidSelector,
                                format!("invalid CSS selector {selector:?}: {err_msg}"),
                            ));
                        }
                        if res.node_id > 0 {
                            self.verify_binding(binding, options).await?;
                            return Ok(WaitForSelectorOutcome::Matched);
                        }
                        // Selector is not present yet: periodically re-inspect the DOM so an
                        // in-place verification interstitial fails fast instead of burning the
                        // deadline, while preserving status-200 login hydration (do NOT abort on
                        // status-200 `Blocked`).
                        let now = Instant::now();
                        if last_gate_check.is_none_or(|checked_at| {
                            now.saturating_duration_since(checked_at) >= EARLY_GATE_RECHECK_INTERVAL
                        }) {
                            let html = self.read_outer_html(max_bytes).await?;
                            self.verify_binding(binding, options).await?;
                            last_gate_check = Some(Instant::now());
                            if self.is_early_gate(&binding.url, &html, false) {
                                return Ok(WaitForSelectorOutcome::EarlyGate(html));
                            }
                        }
                    }
                    RpcCallOutcome::RpcErr(err) if err.code == CDP_ERR_SERVER_ERROR => {
                        // Syntax was pre-validated by selector::is_valid_css_selector; retry on stale node.
                        last_gate_check = None;
                    }
                    RpcCallOutcome::RpcErr(err) => {
                        return Err(rpc_failure_err(
                            "DOM.querySelector",
                            &err,
                            TransportErrorKind::InvalidSelector,
                        ));
                    }
                }
            }

            if Instant::now() >= self.deadline {
                return Err(cdp_err(
                    TransportErrorKind::Timeout,
                    format!(
                        "timed out waiting for selector {selector:?} on {}",
                        binding.url
                    ),
                ));
            }
            self.pump_until(Instant::now() + SELECTOR_POLL_INTERVAL)
                .await?;
        }
    }

    fn is_early_gate(&self, binding_url: &str, html: &str, include_status_200_block: bool) -> bool {
        let mut parsed = None;
        let cls = crate::policy::classify_response_with_context(
            200,
            true,
            self.expected_origin.as_ref().map(Url::as_str),
            Some(binding_url),
            html,
            &mut parsed,
        );
        let is_gate = matches!(cls, crate::policy::ResponseClassification::Challenge { .. })
            || (include_status_200_block
                && matches!(cls, crate::policy::ResponseClassification::Blocked { .. }));
        is_gate
            || crate::policy::classify::detect_interstitial_challenge_with_parsed(html, &mut parsed)
                .is_some()
    }

    fn build_render_result(
        &self,
        binding: AttachedDocumentBinding,
        html: String,
        axtree_text: Option<String>,
    ) -> CdpRenderResult {
        let imperative_tools = self
            .cdp_tools
            .iter()
            .filter(|t| t.source == WebMcpToolSource::Imperative)
            .cloned()
            .collect();
        CdpRenderResult {
            html,
            final_url: binding.url,
            status_code: 0,
            content_type: binding.mime_type.or_else(|| Some("text/html".to_string())),
            link_header: None,
            diagnostics: DiagnosticHeaders::default(),
            axtree_text,
            imperative_tools,
            capture_meta: BrowserCaptureMetadata::default(),
        }
    }

    async fn read_axtree(&mut self, frame_id: &str, max_bytes: usize) -> Result<String> {
        let outcome = self
            .call_typed::<_, serde_json::Value>(
                "Accessibility.getFullAXTree",
                serde_json::json!({ "frameId": frame_id }),
            )
            .await?;
        self.check_not_invalidated()?;
        format_bounded_axtree_outcome(outcome, max_bytes)
    }

    pub(super) async fn execute(&mut self, options: &CdpRenderOptions) -> Result<CdpRenderResult> {
        let _: EmptyReply = self
            .call_required("Page.enable", serde_json::json!({}))
            .await?;
        let _ = self
            .call_best_effort("DOM.enable", serde_json::json!({}))
            .await?;

        let frame_tree: FrameTreeReply = self
            .call_required("Page.getFrameTree", serde_json::json!({}))
            .await?;
        let binding = self.validate_frame_binding(&frame_tree.frame_tree.frame, options)?;
        self.binding = Some(binding.clone());

        if self
            .call_best_effort("WebMCP.enable", serde_json::json!({}))
            .await?
        {
            self.pump_until(Instant::now() + Duration::from_millis(100))
                .await?;
        }

        let max_bytes = if options.max_response_bytes > 0 {
            options.max_response_bytes
        } else {
            MAX_HTML_BYTES
        };

        let mut outer_html = self.read_outer_html(max_bytes).await?;
        self.verify_binding(&binding, options).await?;

        if (options.wait_for_selector.is_some() || options.capture_axtree)
            && self.is_early_gate(
                &binding.url,
                &outer_html,
                options.wait_for_selector.is_none(),
            )
        {
            // Fail fast on active challenges/interstitials before waiting on
            // `--wait-for-selector` (preserving transient status-200 login hydration),
            // and fail fast on challenges/walls before capturing the accessibility tree.
            return Ok(self.build_render_result(binding, outer_html, None));
        }

        if let Some(selector) = options.wait_for_selector.as_deref() {
            match self
                .wait_for_selector(selector, &binding, options, max_bytes)
                .await?
            {
                WaitForSelectorOutcome::Matched => {
                    outer_html = self.read_outer_html(max_bytes).await?;
                }
                WaitForSelectorOutcome::EarlyGate(early_html) => {
                    return Ok(self.build_render_result(binding, early_html, None));
                }
            }
        }

        let axtree_text = if options.capture_axtree
            && !(options.wait_for_selector.is_some()
                && self.is_early_gate(&binding.url, &outer_html, true))
        {
            Some(self.read_axtree(&binding.frame_id, max_bytes).await?)
        } else {
            None
        };

        self.verify_binding(&binding, options).await?;

        Ok(self.build_render_result(binding, outer_html, axtree_text))
    }

    pub(super) async fn teardown(&mut self) {
        if self.ws_broken {
            return;
        }
        let teardown_deadline = Instant::now() + TEARDOWN_GRACE;
        let _ = tokio::time::timeout_at(teardown_deadline, self.ws.close()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::ws::{accept_server_with_headers, WsMessage};
    use super::super::{CdpRenderOptions, CdpRenderer};
    use crate::context::{RuntimeConfig, RuntimeContext};
    use crate::fetch::{fetch_target, FetchError, FetchOptions, FetchTarget};
    use crate::policy::RenderMode;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::net::TcpListener;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[tokio::test]
    async fn passive_attach_wait_for_selector_rechecks_in_place_interstitial_but_allows_login_hydration(
    ) {
        let mode = Arc::new(Mutex::new("interstitial"));
        let axtree_calls = Arc::new(AtomicU64::new(0));
        let mode_bg = Arc::clone(&mode);
        let axtree_bg = Arc::clone(&axtree_calls);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let mode = Arc::clone(&mode_bg);
                let axtree_calls = Arc::clone(&axtree_bg);
                tokio::spawn(async move {
                    let Ok(mut ws) = accept_server_with_headers(stream, |_, _| Ok(())).await else {
                        return;
                    };
                    let mut queries = 0u64;
                    while let Ok(Some(msg)) = ws.recv().await {
                        match msg {
                            WsMessage::Text(text) => {
                                let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
                                else {
                                    continue;
                                };
                                let id = val["id"].as_i64().unwrap_or(0);
                                let method = val["method"].as_str().unwrap_or("");
                                let reply = |result: serde_json::Value| {
                                    WsMessage::Text(
                                        json!({ "id": id, "result": result }).to_string(),
                                    )
                                };
                                let current = *mode.lock().unwrap();
                                let out = match method {
                                    "Page.enable" | "DOM.enable" | "WebMCP.enable" => {
                                        reply(json!({}))
                                    }
                                    "Page.getFrameTree" => reply(json!({
                                        "frameTree": {
                                            "frame": {
                                                "id": "main-attach",
                                                "loaderId": "ldr-attach",
                                                "url": "https://portal.example.com/article",
                                                "securityOrigin": "https://portal.example.com",
                                                "mimeType": "text/html"
                                            }
                                        }
                                    })),
                                    "DOM.getDocument" => reply(json!({ "root": { "nodeId": 1 } })),
                                    "DOM.getOuterHTML" => {
                                        let html = match current {
                                            "interstitial" if queries >= 1 => {
                                                "<html><head><title>Verify you are human</title></head><body><main><p>Verify you are human. Complete the challenge below.</p></main></body></html>"
                                            }
                                            "login_hydration" | "initial_login_hydration"
                                                if queries >= 7 =>
                                            {
                                                "<html><head><title>Article</title></head><body><main><article id=\"article\"><h1>Hydrated</h1><p>Full body after transient status-200 login form.</p></article></main></body></html>"
                                            }
                                            "login_hydration" if queries >= 1 => {
                                                "<html><head><title>Sign in</title></head><body><main><h1>Sign in</h1><form action=\"/login\"><label>Email<input type=\"email\"></label><label>Password<input type=\"password\"></label><button type=\"submit\">Log in</button></form></main></body></html>"
                                            }
                                            "initial_login_hydration" => {
                                                "<html><head><title>Sign in</title></head><body><main><h1>Sign in</h1><form action=\"/login\"><label>Email<input type=\"email\"></label><label>Password<input type=\"password\"></label><button type=\"submit\">Log in</button></form></main></body></html>"
                                            }
                                            _ => {
                                                "<html><body><div id=\"root\"></div><script>/* loading */</script></body></html>"
                                            }
                                        };
                                        reply(json!({ "outerHTML": html }))
                                    }
                                    "DOM.querySelector" => {
                                        queries += 1;
                                        if matches!(
                                            current,
                                            "login_hydration" | "initial_login_hydration"
                                        ) && queries >= 7
                                        {
                                            reply(json!({ "nodeId": 42 }))
                                        } else {
                                            reply(json!({ "nodeId": 0 }))
                                        }
                                    }
                                    "Accessibility.getFullAXTree" => {
                                        axtree_calls.fetch_add(1, Ordering::SeqCst);
                                        reply(json!({ "nodes": [] }))
                                    }
                                    _ => WsMessage::Text(
                                        json!({
                                            "id": id,
                                            "error": { "code": -32601, "message": "Method not found" }
                                        })
                                        .to_string(),
                                    ),
                                };
                                if ws.send(out).await.is_err() {
                                    return;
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

        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-attach-recheck-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();
        let cdp_page_url = format!("ws://{addr}/devtools/page/tab-1");

        // 1. Direct render_attached returns EarlyGate result with unobserved status_code == 0 well before timeout.
        let renderer = CdpRenderer::new(cdp_page_url.clone(), state_dir.clone(), None);
        let t0 = std::time::Instant::now();
        let early = renderer
            .render_attached(
                Some("https://portal.example.com/"),
                &CdpRenderOptions {
                    wait_for_selector: Some("#article".to_string()),
                    ..Default::default()
                },
                Duration::from_secs(10),
            )
            .await
            .expect("in-place interstitial must return EarlyGate render result");
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "recheck must abort well before 10s deadline (elapsed={:?})",
            t0.elapsed()
        );
        assert_eq!(early.status_code, 0);
        assert!(early.html.contains("Verify you are human"));

        // 2. End-to-end passive attach surfaces FetchError::Challenge with status 0 (exit code 2).
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            cdp_url: Some(cdp_page_url),
            timeout: Duration::from_secs(10),
            cdp_timeout: Duration::from_secs(10),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap();
        let t1 = std::time::Instant::now();
        let err = fetch_target(
            &ctx,
            FetchTarget::AttachCdp {
                expected_origin: Some("https://portal.example.com/".to_string()),
            },
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("in-place verification interstitial must classify as Challenge");
        assert!(t1.elapsed() < Duration::from_secs(3));
        assert!(
            matches!(err, FetchError::Challenge { status: 0, .. }),
            "expected Challenge(status=0), got {err:?}"
        );
        assert_eq!(err.exit_code(), 2);

        // 3. Inverse: transient status-200 login form during wait_for_selector must NOT abort early.
        *mode.lock().unwrap() = "login_hydration";
        let hydrated = fetch_target(
            &ctx,
            FetchTarget::AttachCdp {
                expected_origin: Some("https://portal.example.com/".to_string()),
            },
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("transient status-200 login form must wait for selector hydration");
        assert_eq!(hydrated.status_code, 0);
        assert!(hydrated
            .content
            .contains("Full body after transient status-200 login form."));

        // 4. Status-200 login form present on the VERY FIRST snapshot also waits and hydrates to #article.
        *mode.lock().unwrap() = "initial_login_hydration";
        let initial_hydrated = fetch_target(
            &ctx,
            FetchTarget::AttachCdp {
                expected_origin: Some("https://portal.example.com/".to_string()),
            },
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("initial status-200 login form must wait for selector hydration");
        assert_eq!(initial_hydrated.status_code, 0);
        assert!(initial_hydrated
            .content
            .contains("Full body after transient status-200 login form."));

        // 5. Inverse: without --wait-for-selector, capture_axtree still aborts before getFullAXTree on a login wall.
        axtree_calls.store(0, Ordering::SeqCst);
        let blocked_axtree = fetch_target(
            &ctx,
            FetchTarget::AttachCdp {
                expected_origin: Some("https://portal.example.com/".to_string()),
            },
            &FetchOptions {
                render: RenderMode::Cdp,
                extract: crate::extract::ExtractOptions {
                    format: crate::extract::OutputFormat::Axtree,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .expect_err("login wall without wait_for_selector must abort before AXTree capture");
        assert!(
            matches!(blocked_axtree, FetchError::Blocked { status: 0, .. }),
            "expected Blocked(status=0), got {blocked_axtree:?}"
        );
        assert_eq!(
            axtree_calls.load(Ordering::SeqCst),
            0,
            "Accessibility.getFullAXTree must not be called on an initial login wall"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
