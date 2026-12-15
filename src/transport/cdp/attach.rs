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
    validate_target_url, CdpRenderOptions, CdpRenderResult, CDP_ERR_METHOD_NOT_FOUND,
    CDP_ERR_SERVER_ERROR, MAX_EVENT_BYTES, MAX_HTML_BYTES, MAX_UNSOLICITED_EVENTS,
    SELECTOR_POLL_INTERVAL, TEARDOWN_GRACE,
};
use crate::extract::{WebMcpToolDescriptor, WebMcpToolSource};
use crate::transport::reveal::BrowserCaptureMetadata;
use crate::transport::{ResponseTooLargeError, TransportErrorKind};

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
    ) -> Result<()> {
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
                RpcCallOutcome::RpcErr(err) if err.code == CDP_ERR_SERVER_ERROR => 0,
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
                            return Ok(());
                        }
                    }
                    RpcCallOutcome::RpcErr(err) if err.code == CDP_ERR_SERVER_ERROR => {
                        // Syntax was pre-validated by selector::is_valid_css_selector; retry on stale node.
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

        if options.wait_for_selector.is_some() || options.capture_axtree {
            // Fail fast on active challenges or walls before waiting on `--wait-for-selector`
            // or capturing the accessibility tree.
            let mut pre_parsed = None;
            let pre_cls = crate::policy::classify_response_with_context(
                200,
                true,
                self.expected_origin.as_ref().map(Url::as_str),
                Some(&binding.url),
                &outer_html,
                &mut pre_parsed,
            );
            let early_block = matches!(
                pre_cls,
                crate::policy::ResponseClassification::Challenge { .. }
                    | crate::policy::ResponseClassification::Blocked { .. }
            )
                || crate::policy::classify::detect_interstitial_challenge_with_parsed(
                    &outer_html,
                    &mut pre_parsed,
                )
                .is_some();
            if early_block {
                let imperative_tools = self
                    .cdp_tools
                    .iter()
                    .filter(|t| t.source == WebMcpToolSource::Imperative)
                    .cloned()
                    .collect();
                return Ok(CdpRenderResult {
                    html: outer_html,
                    final_url: binding.url,
                    status_code: 0,
                    content_type: binding.mime_type.or_else(|| Some("text/html".to_string())),
                    link_header: None,
                    axtree_text: None,
                    imperative_tools,
                    capture_meta: BrowserCaptureMetadata::default(),
                });
            }
        }

        if let Some(selector) = options.wait_for_selector.as_deref() {
            self.wait_for_selector(selector, &binding, options).await?;
            outer_html = self.read_outer_html(max_bytes).await?;
        }

        let axtree_text = if options.capture_axtree {
            Some(self.read_axtree(&binding.frame_id, max_bytes).await?)
        } else {
            None
        };

        self.verify_binding(&binding, options).await?;

        let imperative_tools = self
            .cdp_tools
            .iter()
            .filter(|t| t.source == WebMcpToolSource::Imperative)
            .cloned()
            .collect();
        Ok(CdpRenderResult {
            html: outer_html,
            final_url: binding.url,
            status_code: 0,
            content_type: binding.mime_type.or_else(|| Some("text/html".to_string())),
            link_header: None,
            axtree_text,
            imperative_tools,
            capture_meta: BrowserCaptureMetadata::default(),
        })
    }

    pub(super) async fn teardown(&mut self) {
        if self.ws_broken {
            return;
        }
        let teardown_deadline = Instant::now() + TEARDOWN_GRACE;
        let _ = tokio::time::timeout_at(teardown_deadline, self.ws.close()).await;
    }
}
