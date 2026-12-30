use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use tokio::time::Instant;
use url::Url;

use super::ws::{MaybeTlsStream, WsMessage, WsStream};
use super::{
    cdp_err, header_case_insensitive, is_ip_self_ssrf, is_url_self_ssrf, map_ws_error,
    normalize_link_header, origin_and_path_changed, parse_event_params, rpc_failure_err,
    CdpAuthSeed, CdpRenderOptions, CdpRenderResult, WaitForSelectorOutcome,
    CDP_ERR_METHOD_NOT_FOUND, CDP_ERR_SERVER_ERROR, EARLY_GATE_RECHECK_INTERVAL, MAX_EVENT_BYTES,
    MAX_HTML_BYTES, MAX_UNSOLICITED_EVENTS, PAGE_STATE_FALLBACK_SETTLE, PAGE_STATE_MAX_WAIT,
    PAGE_STATE_POLL_INTERVAL, SELECTOR_POLL_INTERVAL, TEARDOWN_GRACE,
};
use crate::auth::storage_state::CanonicalOrigin;
use crate::auth::SecretString;
use crate::classify::{
    classify_response_with_headers, detect_interstitial_challenge_with_parsed,
    ResponseClassification,
};
use crate::extract::is_html_content_type;
use crate::policy::{is_local_or_private_host, is_safe_redirect_url};
use crate::transport::reveal::{
    build_cdp_reveal_eval_js, is_indexable_json_mime, BrowserCaptureMetadata, CapturedDataset,
    RevealedPanelSnapshot, MAX_RAW_CAPTURED_DATASETS,
};
use crate::transport::{
    ChallengeTransportError, DiagnosticHeaders, ResponseTooLargeError, TransportError,
    TransportErrorKind,
};

pub(super) struct CdpSession {
    ws: WsStream<MaybeTlsStream>,
    deadline: Instant,
    cdp_url: Url,
    cdp_peer_ip: IpAddr,
    cdp_port: u16,
    initial_target_url: Url,
    allow_local_targets: bool,
    is_page_endpoint: bool,
    next_id: i64,
    pending_target: Option<i64>,
    created_browser_context_id: Option<String>,
    created_target_id: Option<String>,
    session_id: Option<String>,
    auth_seed: Option<Arc<CdpAuthSeed>>,
    pending_replies: HashMap<i64, PendingReply>,
    unsolicited_events: usize,
    unsolicited_event_bytes: usize,
    state: SessionEventState,
    ws_broken: bool,
}

#[derive(Default)]
struct SessionEventState {
    main_frame_id: Option<String>,
    main_request_id: Option<String>,
    main_loader_id: Option<String>,
    final_url: Option<String>,
    status_code: u16,
    content_type: Option<String>,
    link_header: Option<String>,
    diagnostics: DiagnosticHeaders,
    document_generation: u64,
    load_fired: bool,
    terminal_error: Option<TransportError>,
    blocked_any_interception: bool,
    xhr_get_requests: HashSet<String>,
    captured_datasets: Vec<CapturedDataset>,
}

#[derive(Debug, PartialEq, Eq)]
enum DocumentResponse {
    Other,
    ConflictingIdentity,
    Current,
}

impl SessionEventState {
    fn begin_document(&mut self, request_id: String, loader_id: Option<String>) {
        // A redirect can reuse both IDs. The selected request always starts
        // with empty response metadata, even when no response event follows.
        self.main_request_id = Some(request_id);
        self.main_loader_id = loader_id.filter(|id| !id.is_empty());
        self.final_url = None;
        self.status_code = 0;
        self.content_type = None;
        self.link_header = None;
        self.diagnostics = DiagnosticHeaders::default();
        self.load_fired = false;
        self.document_generation = self.document_generation.wrapping_add(1);
    }

    fn loader_conflicts(&self, loader_id: Option<&str>) -> bool {
        matches!((self.main_loader_id.as_deref(), loader_id),
            (Some(active), Some(seen)) if !seen.is_empty() && active != seen)
    }

    fn document_response(&self, response: &ResponseReceivedParams) -> DocumentResponse {
        if response.resource_type.as_deref() != Some("Document") {
            return DocumentResponse::Other;
        }
        // Older agents can omit frameId or loaderId. Require a positive
        // match and agreement from every other available identity. A frame
        // can outlive multiple requests, and loaderId need not equal requestId.
        let frame_matches = response.frame_id.is_some() && response.frame_id == self.main_frame_id;
        let request_matches = self.main_request_id.as_ref() == Some(&response.request_id);
        let loader = response.loader_id.as_deref().filter(|id| !id.is_empty());
        let loader_matches =
            self.main_loader_id.as_deref() == Some(loader.unwrap_or(&response.request_id));
        if !frame_matches && !request_matches && !loader_matches {
            return DocumentResponse::Other;
        }
        if response.request_id.is_empty()
            || (response.frame_id.is_some() && !frame_matches)
            || (self.main_request_id.is_some() && !request_matches)
            || self.loader_conflicts(loader)
        {
            return DocumentResponse::ConflictingIdentity;
        }
        DocumentResponse::Current
    }
}

#[derive(Serialize)]
pub(super) struct RpcRequest<'a, P: Serialize> {
    pub(super) id: i64,
    pub(super) method: &'a str,
    pub(super) params: P,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    pub(super) session_id: Option<&'a str>,
}

#[derive(Deserialize)]
pub(super) struct RpcError {
    pub(super) code: i64,
    #[serde(default)]
    pub(super) message: String,
}

#[derive(Deserialize)]
pub(super) struct RpcHeader {
    pub(super) id: Option<i64>,
    pub(super) method: Option<String>,
    #[serde(rename = "sessionId")]
    pub(super) session_id: Option<String>,
    pub(super) error: Option<RpcError>,
}

#[derive(Deserialize)]
pub(super) struct RpcEnvelope<R> {
    pub(super) result: Option<R>,
    pub(super) error: Option<RpcError>,
}

pub(super) fn decode_rpc_envelope<R: for<'de> Deserialize<'de>>(
    method: &str,
    text: &str,
) -> Result<RpcCallOutcome<R>> {
    let envelope: RpcEnvelope<R> = serde_json::from_str(text).map_err(|e| {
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

#[derive(Deserialize)]
pub(super) struct RpcEventEnvelope<P> {
    pub(super) params: Option<P>,
}

#[derive(Deserialize)]
pub(super) struct EmptyReply {}

#[derive(Deserialize)]
struct CreateBrowserContextReply {
    #[serde(rename = "browserContextId")]
    browser_context_id: String,
}

#[derive(Deserialize)]
struct TargetInfoReply {
    #[serde(rename = "targetInfo")]
    target_info: TargetInfoPayload,
}

#[derive(Deserialize)]
struct TargetInfoPayload {
    #[serde(rename = "targetId", default)]
    target_id: String,
    #[serde(rename = "browserContextId", default)]
    browser_context_id: Option<String>,
}

#[derive(Deserialize)]
struct AddScriptOnNewDocumentReply {
    identifier: String,
}

#[derive(Deserialize)]
struct AttachedToTargetParams {
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "targetInfo")]
    target_info: TargetInfoPayload,
    #[serde(rename = "waitingForDebugger", default)]
    waiting_for_debugger: Option<bool>,
}

#[derive(Deserialize)]
struct CloseTargetReply {
    #[serde(default = "default_true")]
    success: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct CreateTargetReply {
    #[serde(rename = "targetId")]
    target_id: String,
}

#[derive(Deserialize)]
struct AttachTargetReply {
    #[serde(rename = "sessionId")]
    session_id: String,
}

#[derive(Deserialize)]
pub(super) struct FrameTreeReply {
    #[serde(rename = "frameTree")]
    pub(super) frame_tree: FrameTreeNode,
}

#[derive(Deserialize)]
pub(super) struct FrameTreeNode {
    pub(super) frame: FrameTreeFrame,
}

#[derive(Deserialize)]
pub(super) struct FrameTreeFrame {
    pub(super) id: String,
    #[serde(rename = "loaderId", default)]
    pub(super) loader_id: String,
    #[serde(default)]
    pub(super) url: String,
    #[serde(rename = "urlFragment", default)]
    pub(super) url_fragment: Option<String>,
    #[serde(rename = "securityOrigin", default)]
    pub(super) security_origin: Option<String>,
    #[serde(rename = "mimeType", default)]
    pub(super) mime_type: Option<String>,
    #[serde(rename = "unreachableUrl", default)]
    pub(super) unreachable_url: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct FrameStartedLoadingParams {
    #[serde(rename = "frameId")]
    pub(super) frame_id: String,
}

#[derive(Deserialize)]
struct NavigateReply {
    #[serde(rename = "loaderId")]
    loader_id: Option<String>,
    #[serde(rename = "errorText")]
    error_text: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct GetDocumentReply {
    pub(super) root: DocumentRootNode,
}

#[derive(Deserialize)]
pub(super) struct DocumentRootNode {
    #[serde(rename = "nodeId")]
    pub(super) node_id: i64,
}

#[derive(Deserialize)]
pub(super) struct QuerySelectorReply {
    #[serde(rename = "nodeId", default)]
    pub(super) node_id: i64,
    #[serde(default)]
    pub(super) error: Option<String>,
}

#[derive(Deserialize)]
struct PageStateReply {
    seq: Option<i64>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct OuterHtmlReply {
    #[serde(rename = "outerHTML")]
    pub(super) outer_html: String,
}

#[derive(Deserialize)]
struct RuntimeEvaluateReply {
    result: RuntimeRemoteObject,
    #[serde(rename = "exceptionDetails")]
    exception_details: Option<RuntimeExceptionDetails>,
}

#[derive(Deserialize)]
struct RuntimeRemoteObject {
    value: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct RuntimeExceptionDetails {
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
struct RevealScriptOutcome {
    #[serde(default)]
    revealed_panels: Vec<RevealedPanelSnapshot>,
    #[serde(default)]
    reveal_capped: bool,
    #[serde(default)]
    scroll_steps_performed: usize,
    #[serde(default)]
    navigated: bool,
    #[serde(default)]
    challenge_detected: bool,
    #[serde(default)]
    warning: Option<String>,
}

#[derive(Deserialize)]
struct FetchRequestPausedParams {
    #[serde(rename = "requestId")]
    request_id: String,
    request: FetchPausedRequest,
    #[serde(rename = "frameId")]
    pub(super) frame_id: Option<String>,
    #[serde(rename = "resourceType")]
    resource_type: Option<String>,
    #[serde(rename = "responseStatusCode", default)]
    response_status_code: Option<u16>,
    #[serde(rename = "responseHeaders", default)]
    response_headers: Option<Vec<FetchHeaderEntry>>,
}

#[derive(Deserialize, Serialize)]
struct FetchHeaderEntry {
    pub(super) name: String,
    value: String,
}

struct PendingDocumentResponse {
    request_id: String,
    response_code: u16,
    response_headers: Vec<FetchHeaderEntry>,
}

enum PendingReply {
    Ignore,
    ChildTargetClose,
    DocumentResponseBody(PendingDocumentResponse),
    AuthCommandAck,
}

#[derive(Deserialize)]
struct FetchGetResponseBodyReply {
    body: String,
    #[serde(rename = "base64Encoded", default)]
    base64_encoded: bool,
}

#[derive(Deserialize)]
struct FetchPausedRequest {
    url: String,
}

#[derive(Deserialize)]
struct RequestWillBeSentParams {
    #[serde(rename = "loaderId")]
    loader_id: Option<String>,
    #[serde(rename = "requestId")]
    request_id: String,
    #[serde(rename = "frameId")]
    pub(super) frame_id: Option<String>,
    #[serde(rename = "type")]
    resource_type: Option<String>,
    request: RequestInfo,
    #[serde(rename = "redirectResponse")]
    redirect_response: Option<ResponseUrlOnly>,
}

#[derive(Deserialize)]
struct RequestInfo {
    url: String,
    #[serde(default)]
    method: Option<String>,
}

#[derive(Deserialize)]
struct ResponseUrlOnly {
    url: String,
}

#[derive(Deserialize)]
struct ResponseReceivedParams {
    #[serde(rename = "loaderId")]
    loader_id: Option<String>,
    #[serde(rename = "requestId")]
    request_id: String,
    #[serde(rename = "frameId")]
    pub(super) frame_id: Option<String>,
    #[serde(rename = "type")]
    resource_type: Option<String>,
    response: NetworkResponsePayload,
}

#[derive(Deserialize)]
struct NetworkResponsePayload {
    url: String,
    status: u16,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(rename = "mimeType", default)]
    mime_type: String,
    #[serde(rename = "encodedDataLength", default)]
    encoded_data_length: Option<f64>,
}

#[derive(Deserialize)]
struct LoadingFailedParams {
    #[serde(rename = "requestId")]
    request_id: String,
    #[serde(rename = "errorText", default)]
    error_text: String,
}

#[derive(Deserialize)]
pub(super) struct FrameNavigatedParams {
    pub(super) frame: NavigatedFrame,
}

#[derive(Deserialize)]
pub(super) struct NavigatedFrame {
    pub(super) id: String,
    #[serde(rename = "loaderId")]
    loader_id: Option<String>,
    pub(super) url: String,
    #[serde(rename = "urlFragment")]
    pub(super) url_fragment: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct NavigatedWithinDocumentParams {
    #[serde(rename = "frameId")]
    pub(super) frame_id: String,
    pub(super) url: String,
}

pub(super) enum RpcCallOutcome<R> {
    Ok(R),
    RpcErr(RpcError),
}

pub(super) struct CdpSessionConfig {
    pub(super) deadline: Instant,
    pub(super) cdp_url: Url,
    pub(super) cdp_peer_ip: IpAddr,
    pub(super) cdp_port: u16,
    pub(super) initial_target_url: Url,
    pub(super) allow_local_targets: bool,
    pub(super) is_page_endpoint: bool,
    pub(super) auth_seed: Option<Arc<CdpAuthSeed>>,
}

impl CdpSession {
    pub(super) fn new(ws: WsStream<MaybeTlsStream>, cfg: CdpSessionConfig) -> Self {
        Self {
            ws,
            deadline: cfg.deadline,
            cdp_url: cfg.cdp_url,
            cdp_peer_ip: cfg.cdp_peer_ip,
            cdp_port: cfg.cdp_port,
            initial_target_url: cfg.initial_target_url,
            allow_local_targets: cfg.allow_local_targets,
            is_page_endpoint: cfg.is_page_endpoint,
            next_id: 1,
            pending_target: None,
            created_browser_context_id: None,
            created_target_id: None,
            session_id: None,
            auth_seed: cfg.auth_seed,
            pending_replies: HashMap::new(),
            unsolicited_events: 0,
            unsolicited_event_bytes: 0,
            state: SessionEventState::default(),
            ws_broken: false,
        }
    }

    fn alloc_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn send_raw<P: Serialize>(
        &mut self,
        id: i64,
        method: &str,
        params: P,
        session_id: Option<&str>,
        deadline: Instant,
    ) -> Result<()> {
        let req = RpcRequest {
            id,
            method,
            params,
            session_id,
        };
        let encoded = serde_json::to_string(&req).map_err(|e| {
            cdp_err(
                TransportErrorKind::ProtocolMismatch,
                format!("failed to serialize CDP request {method}: {e}"),
            )
        })?;
        let now = Instant::now();
        if now >= deadline {
            return Err(cdp_err(
                TransportErrorKind::Timeout,
                format!("CDP send timed out for {method}"),
            ));
        }
        match tokio::time::timeout_at(deadline, self.ws.send_text(&encoded)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(ws_err)) => {
                self.ws_broken = true;
                Err(map_ws_error(ws_err))
            }
            Err(_) => Err(cdp_err(
                TransportErrorKind::Timeout,
                format!("CDP send timed out for {method}"),
            )),
        }
    }

    async fn send_tracked_cmd<P: Serialize>(
        &mut self,
        method: &str,
        params: P,
        use_session: bool,
        kind: PendingReply,
        deadline: Instant,
    ) -> Result<()> {
        let cmd_id = self.alloc_id();
        self.pending_replies.insert(cmd_id, kind);
        let sid = use_session.then(|| self.session_id.clone()).flatten();
        if let Err(err) = self
            .send_raw(cmd_id, method, params, sid.as_deref(), deadline)
            .await
        {
            self.pending_replies.remove(&cmd_id);
            return Err(err);
        }
        Ok(())
    }

    async fn call_typed<P: Serialize, R: for<'de> Deserialize<'de>>(
        &mut self,
        method: &str,
        params: P,
        use_session: bool,
    ) -> Result<RpcCallOutcome<R>> {
        let id = self.alloc_id();
        let sid = use_session.then(|| self.session_id.clone()).flatten();
        self.send_raw(id, method, params, sid.as_deref(), self.deadline)
            .await?;

        if let Some(err) = self.state.terminal_error.take() {
            return Err(anyhow::Error::new(err));
        }
        let text = self.read_until_reply(id, self.deadline).await?;
        decode_rpc_envelope(method, &text)
    }

    async fn call_required<P: Serialize, R: for<'de> Deserialize<'de>>(
        &mut self,
        method: &str,
        params: P,
        use_session: bool,
    ) -> Result<R> {
        match self.call_typed(method, params, use_session).await? {
            RpcCallOutcome::Ok(r) => Ok(r),
            RpcCallOutcome::RpcErr(err) => Err(rpc_failure_err(
                &format!("CDP {method}"),
                &err,
                TransportErrorKind::LoadError,
            )),
        }
    }

    async fn poll_ws_step(
        &mut self,
        awaited_id: Option<i64>,
        deadline: Instant,
        allow_slice_timeout: bool,
    ) -> Result<Option<Option<String>>> {
        if let Some(err) = self.state.terminal_error.take() {
            return Err(anyhow::Error::new(err));
        }
        if Instant::now() >= deadline {
            if allow_slice_timeout && Instant::now() < self.deadline {
                return Ok(None);
            }
            return Err(cdp_err(
                TransportErrorKind::Timeout,
                format!("CDP operation timed out for {}", self.initial_target_url),
            ));
        }
        match tokio::time::timeout_at(deadline, self.ws.recv()).await {
            Ok(Ok(Some(msg))) => {
                let matched = self.process_ws_message(msg, awaited_id, deadline).await?;
                if let Some(err) = self.state.terminal_error.take() {
                    return Err(anyhow::Error::new(err));
                }
                Ok(Some(matched))
            }
            Ok(Err(ws_err)) => {
                self.ws_broken = true;
                Err(map_ws_error(ws_err))
            }
            Ok(Ok(None)) => {
                self.ws_broken = true;
                Err(cdp_err(
                    TransportErrorKind::Network,
                    "CDP WebSocket closed before response completed",
                ))
            }
            Err(_) => {
                if allow_slice_timeout && Instant::now() < self.deadline {
                    Ok(None)
                } else {
                    Err(cdp_err(
                        TransportErrorKind::Timeout,
                        format!("CDP operation timed out for {}", self.initial_target_url),
                    ))
                }
            }
        }
    }

    async fn pump_until(&mut self, stop_at: Instant) -> Result<()> {
        let target_deadline = self.deadline.min(stop_at);
        while self
            .poll_ws_step(None, target_deadline, true)
            .await?
            .is_some()
        {}
        Ok(())
    }

    async fn read_next_message(
        &mut self,
        awaited_id: Option<i64>,
        deadline: Instant,
    ) -> Result<Option<String>> {
        Ok(self
            .poll_ws_step(awaited_id, deadline, false)
            .await?
            .flatten())
    }

    async fn read_until_reply(&mut self, awaited_id: i64, deadline: Instant) -> Result<String> {
        loop {
            if let Some(matched) = self.read_next_message(Some(awaited_id), deadline).await? {
                return Ok(matched);
            }
        }
    }

    async fn process_ws_message(
        &mut self,
        msg: WsMessage,
        awaited_id: Option<i64>,
        reply_deadline: Instant,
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
                    if let Some(pending_kind) = self.pending_replies.remove(&msg_id) {
                        match pending_kind {
                            PendingReply::Ignore => {}
                            PendingReply::ChildTargetClose => {
                                let confirmed =
                                    serde_json::from_str::<RpcEnvelope<CloseTargetReply>>(raw)
                                        .ok()
                                        .is_some_and(|env| {
                                            env.error.is_none()
                                                && env.result.is_some_and(|reply| reply.success)
                                        });
                                if !confirmed {
                                    self.set_terminal_error(cdp_err(
                                        TransportErrorKind::ProtocolMismatch,
                                        "failed to confirm termination of unauthorized CDP child target",
                                    ));
                                }
                            }
                            PendingReply::DocumentResponseBody(pending) => {
                                let parsed = serde_json::from_str::<
                                    RpcEnvelope<FetchGetResponseBodyReply>,
                                >(raw)
                                .ok()
                                .filter(|env| env.error.is_none())
                                .and_then(|env| env.result);
                                if let Some(body_reply) = parsed {
                                    use base64::Engine as _;
                                    let body_b64 = if body_reply.base64_encoded {
                                        body_reply.body
                                    } else {
                                        base64::engine::general_purpose::STANDARD
                                            .encode(body_reply.body.as_bytes())
                                    };
                                    if let Err(err) = self
                                        .send_tracked_cmd(
                                            "Fetch.fulfillRequest",
                                            serde_json::json!({
                                                "requestId": pending.request_id,
                                                "responseCode": pending.response_code,
                                                "responseHeaders": pending.response_headers,
                                                "body": body_b64,
                                            }),
                                            true,
                                            PendingReply::AuthCommandAck,
                                            reply_deadline,
                                        )
                                        .await
                                    {
                                        self.set_terminal_error(err);
                                    }
                                } else {
                                    let _ = self
                                        .send_tracked_cmd(
                                            "Fetch.failRequest",
                                            serde_json::json!({
                                                "requestId": pending.request_id,
                                                "errorReason": "BlockedByClient",
                                            }),
                                            true,
                                            PendingReply::Ignore,
                                            reply_deadline,
                                        )
                                        .await;
                                    self.set_terminal_error(cdp_err(
                                        TransportErrorKind::ProtocolMismatch,
                                        "failed to retrieve authenticated Document body for CSP enforcement",
                                    ));
                                }
                            }
                            PendingReply::AuthCommandAck => {
                                if let Some(err) = header.error {
                                    self.set_terminal_error(cdp_err(
                                        TransportErrorKind::ProtocolMismatch,
                                        format!(
                                            "authenticated CDP interception command failed ({}): {}",
                                            err.code, err.message
                                        ),
                                    ));
                                }
                            }
                        }
                        return Ok(None);
                    }
                    if awaited_id == Some(msg_id) {
                        return Ok(Some(text));
                    }
                    return Ok(None);
                }

                self.account_unsolicited(raw.len())?;

                if let Some(method) = header.method.as_deref() {
                    if self.auth_seed.is_some() && method == "Target.attachedToTarget" {
                        self.handle_attached_child_target(raw, reply_deadline)
                            .await?;
                    } else if self.session_id.as_deref() == header.session_id.as_deref() {
                        self.handle_event(method, raw, reply_deadline).await?;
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

    fn validate_event_url(&self, raw_url: &str, context: &str) -> Result<Url> {
        let parsed = Url::parse(raw_url).map_err(|_| {
            cdp_err(
                TransportErrorKind::RedirectBlocked,
                format!("CDP blocked invalid URL during {context}"),
            )
        })?;
        if !is_safe_redirect_url(&self.initial_target_url, &parsed) {
            return Err(cdp_err(
                TransportErrorKind::RedirectBlocked,
                format!("CDP blocked unsafe URL pivot during {context}"),
            ));
        }
        if is_url_self_ssrf(&parsed, &self.cdp_url)
            || is_ip_self_ssrf(&parsed, self.cdp_peer_ip, self.cdp_port)
        {
            return Err(cdp_err(
                TransportErrorKind::RedirectBlocked,
                "CDP blocked self-SSRF request to CDP endpoint",
            ));
        }
        if self.cdp_url.scheme() == "wss"
            && !self.allow_local_targets
            && parsed.host_str().is_some_and(is_local_or_private_host)
        {
            return Err(cdp_err(
                TransportErrorKind::RedirectBlocked,
                "remote wss:// CDP blocked local or private URL",
            ));
        }
        if let Some(ref auth) = self.auth_seed {
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err(cdp_err(
                    TransportErrorKind::RedirectBlocked,
                    "authenticated CDP blocked URL with userinfo",
                ));
            }
            if auth.authorized_origin.scheme() == "https" && parsed.scheme() != "https" {
                return Err(cdp_err(
                    TransportErrorKind::RedirectBlocked,
                    "authenticated CDP blocked https-to-http downgrade",
                ));
            }
            let event_origin = CanonicalOrigin::from_url(&parsed).map_err(|_| {
                cdp_err(
                    TransportErrorKind::RedirectBlocked,
                    "authenticated CDP blocked invalid or IP-literal host",
                )
            })?;
            if event_origin != auth.authorized_origin {
                return Err(cdp_err(
                    TransportErrorKind::RedirectBlocked,
                    format!(
                        "authenticated CDP blocked off-origin request to {}",
                        event_origin.serialized()
                    ),
                ));
            }
        }
        Ok(parsed)
    }

    async fn handle_attached_child_target(
        &mut self,
        raw: &str,
        reply_deadline: Instant,
    ) -> Result<()> {
        let Some(params) = parse_event_params::<AttachedToTargetParams>(raw) else {
            self.set_terminal_error(cdp_err(
                TransportErrorKind::ProtocolMismatch,
                "malformed Target.attachedToTarget event in authenticated CDP session",
            ));
            return Ok(());
        };
        // Never abort our own main target session.
        if self.session_id.as_deref() == Some(params.session_id.as_str())
            || self.created_target_id.as_deref() == Some(params.target_info.target_id.as_str())
        {
            return Ok(());
        }
        // Require non-empty child targetId and paused-at-start state before
        // sending Target.closeTarget; never detach while child could still run.
        if params.target_info.target_id.is_empty() || params.waiting_for_debugger != Some(true) {
            self.set_terminal_error(cdp_err(
                TransportErrorKind::ProtocolMismatch,
                "unauthorized CDP child target attached without valid id or paused debugger state",
            ));
            return Ok(());
        }
        if let Err(err) = self
            .send_tracked_cmd(
                "Target.closeTarget",
                serde_json::json!({ "targetId": params.target_info.target_id }),
                false,
                PendingReply::ChildTargetClose,
                reply_deadline,
            )
            .await
        {
            self.set_terminal_error(err);
        }
        Ok(())
    }

    async fn handle_event(
        &mut self,
        method: &str,
        raw: &str,
        reply_deadline: Instant,
    ) -> Result<()> {
        match method {
            "Fetch.requestPaused" => {
                let Some(params) = parse_event_params::<FetchRequestPausedParams>(raw) else {
                    if self.auth_seed.is_some() {
                        self.set_terminal_error(cdp_err(
                            TransportErrorKind::ProtocolMismatch,
                            "malformed Fetch.requestPaused event in authenticated CDP session",
                        ));
                    }
                    return Ok(());
                };
                // Response stage (authenticated Document responses): enforce an
                // additive CSP header confining WebSocket/connect/frame/worker
                // targets to the exact authorized origin at Blink's network boundary.
                // Chromium caches parsed CSP headers before Fetch.continueResponse
                // on NavigationRequest, so non-redirect Document responses must be
                // re-fulfilled via Fetch.getResponseBody + Fetch.fulfillRequest so
                // Blink's PopulateParsedHeaders enforces the injected CSP.
                if let Some(status_code) = params.response_status_code {
                    if let Some(ref auth) = self.auth_seed {
                        if (300..=399).contains(&status_code)
                            || status_code == 204
                            || status_code == 304
                        {
                            let headers = params.response_headers.unwrap_or_default();
                            return self
                                .send_tracked_cmd(
                                    "Fetch.continueResponse",
                                    serde_json::json!({
                                        "requestId": params.request_id,
                                        "responseCode": status_code,
                                        "responseHeaders": headers,
                                    }),
                                    true,
                                    PendingReply::AuthCommandAck,
                                    reply_deadline,
                                )
                                .await;
                        }
                        // Fetch.getResponseBody returns decoded bytes, so strip
                        // framing/compression headers before Fetch.fulfillRequest.
                        let mut headers: Vec<FetchHeaderEntry> = params
                            .response_headers
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|h| {
                                !h.name.eq_ignore_ascii_case("content-encoding")
                                    && !h.name.eq_ignore_ascii_case("content-length")
                                    && !h.name.eq_ignore_ascii_case("transfer-encoding")
                            })
                            .collect();
                        let http_origin = auth.authorized_origin.serialized();
                        let ws_origin = http_origin.replacen("http", "ws", 1);
                        headers.push(FetchHeaderEntry {
                            name: "Content-Security-Policy".to_string(),
                            value: format!(
                                "connect-src {http_origin} {ws_origin}; frame-src 'none'; child-src 'none'; worker-src 'none'; object-src 'none'"
                            ),
                        });
                        let req_id = params.request_id.clone();
                        return self
                            .send_tracked_cmd(
                                "Fetch.getResponseBody",
                                serde_json::json!({ "requestId": params.request_id }),
                                true,
                                PendingReply::DocumentResponseBody(PendingDocumentResponse {
                                    request_id: req_id,
                                    response_code: status_code,
                                    response_headers: headers,
                                }),
                                reply_deadline,
                            )
                            .await;
                    }
                }

                let is_main_frame = params.resource_type.as_deref() == Some("Document")
                    && (self.state.main_frame_id.is_none()
                        || params.frame_id.as_deref() == self.state.main_frame_id.as_deref());

                let mut verdict =
                    self.validate_event_url(&params.request.url, "Fetch.requestPaused");
                // Chrome guards the other requests of a page itself. A remote browser looks
                // names up on its own network.
                if params.resource_type.as_deref() == Some("Document")
                    && self.cdp_url.scheme() == "ws"
                {
                    if let Ok(url) = &verdict {
                        let named_host = self.initial_target_url.host_str().unwrap_or_default();
                        let remaining = reply_deadline.saturating_duration_since(Instant::now());
                        if let Err(err) =
                            crate::transport::destination::check(url, named_host, remaining).await
                        {
                            verdict = Err(err);
                        }
                    }
                }
                match verdict {
                    Ok(_) => {
                        self.send_tracked_cmd(
                            "Fetch.continueRequest",
                            serde_json::json!({ "requestId": params.request_id }),
                            true,
                            PendingReply::Ignore,
                            reply_deadline,
                        )
                        .await?;
                    }
                    Err(err) => {
                        self.state.blocked_any_interception = true;
                        self.send_tracked_cmd(
                            "Fetch.failRequest",
                            serde_json::json!({
                                "requestId": params.request_id,
                                "errorReason": "BlockedByClient"
                            }),
                            true,
                            PendingReply::Ignore,
                            reply_deadline,
                        )
                        .await?;
                        if is_main_frame {
                            self.set_terminal_error(err);
                        }
                    }
                }
            }
            "Network.requestWillBeSent" => {
                let Some(params) = parse_event_params::<RequestWillBeSentParams>(raw) else {
                    return Ok(());
                };
                if self.auth_seed.is_none()
                    && params
                        .resource_type
                        .as_deref()
                        .is_some_and(|rt| rt == "XHR" || rt == "Fetch")
                    && params
                        .request
                        .method
                        .as_deref()
                        .unwrap_or("GET")
                        .eq_ignore_ascii_case("GET")
                {
                    self.state
                        .xhr_get_requests
                        .insert(params.request_id.clone());
                }
                let matches_main = self.state.main_frame_id.as_deref().is_some_and(|mf| {
                    params.frame_id.as_deref() == Some(mf)
                        && params.resource_type.as_deref() == Some("Document")
                });
                if !matches_main {
                    return Ok(());
                }
                self.state
                    .begin_document(params.request_id, params.loader_id);
                if let Some(redir) = params.redirect_response {
                    if let Err(err) =
                        self.validate_event_url(&redir.url, "Network.requestWillBeSent redirect")
                    {
                        self.set_terminal_error(err);
                        return Ok(());
                    }
                }
                if let Err(err) =
                    self.validate_event_url(&params.request.url, "Network.requestWillBeSent")
                {
                    self.set_terminal_error(err);
                }
            }
            "Network.responseReceived" => {
                let Some(params) = parse_event_params::<ResponseReceivedParams>(raw) else {
                    return Ok(());
                };
                let is_xhr_get = self.state.xhr_get_requests.remove(&params.request_id);
                let document = self.state.document_response(&params);
                if document == DocumentResponse::Other {
                    if self.auth_seed.is_none()
                        && is_xhr_get
                        && matches!(params.resource_type.as_deref(), Some("XHR" | "Fetch"))
                        && (200..300).contains(&params.response.status)
                        && self.state.captured_datasets.len() < MAX_RAW_CAPTURED_DATASETS
                    {
                        let mime_type =
                            header_case_insensitive(&params.response.headers, "content-type")
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    (!params.response.mime_type.trim().is_empty())
                                        .then(|| params.response.mime_type.trim().to_string())
                                });
                        if mime_type.as_deref().is_some_and(is_indexable_json_mime) {
                            let byte_count =
                                header_case_insensitive(&params.response.headers, "content-length")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                                    .or_else(|| {
                                        params
                                            .response
                                            .encoded_data_length
                                            .filter(|v| *v > 0.0 && v.is_finite())
                                            .map(|v| v as usize)
                                    });
                            self.state.captured_datasets.push(CapturedDataset {
                                url: params.response.url,
                                mime_type,
                                byte_count,
                            });
                        }
                    }
                    return Ok(());
                }

                if let Err(err) =
                    self.validate_event_url(&params.response.url, "Network.responseReceived")
                {
                    self.set_terminal_error(err);
                    return Ok(());
                }

                // Even a conflicting main-frame event must pass the existing
                // destination checks. Only a current event can supply metadata.
                if document != DocumentResponse::Current {
                    return Ok(());
                }
                // Response-only agents may omit the request event entirely.
                self.state.main_request_id = Some(params.request_id);
                if self.state.main_loader_id.is_none() {
                    self.state.main_loader_id = params.loader_id.filter(|id| !id.is_empty());
                }
                self.state.status_code = params.response.status;
                self.state.document_generation = self.state.document_generation.wrapping_add(1);
                if self.state.final_url.is_none() && params.response.url != "about:blank" {
                    self.state.final_url = Some(params.response.url);
                }

                let mut diagnostics = DiagnosticHeaders::default();
                for (name, value) in &params.response.headers {
                    for part in value.split('\n') {
                        diagnostics.capture_header(name, part);
                    }
                }
                self.state.diagnostics = diagnostics;

                // A replacement document can omit either header. Never reuse the
                // previous document's MIME type or alternate-link metadata.
                self.state.content_type =
                    header_case_insensitive(&params.response.headers, "content-type")
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            (!params.response.mime_type.trim().is_empty())
                                .then(|| params.response.mime_type.trim().to_string())
                        });
                self.state.link_header = header_case_insensitive(&params.response.headers, "link")
                    .map(|link| normalize_link_header(&link))
                    .filter(|link| !link.is_empty());
            }
            "Page.frameNavigated" => {
                let Some(params) = parse_event_params::<FrameNavigatedParams>(raw) else {
                    return Ok(());
                };
                if self.state.main_frame_id.as_deref() != Some(params.frame.id.as_str()) {
                    return Ok(());
                }
                let reconstructed = format!(
                    "{}{}",
                    params.frame.url,
                    params.frame.url_fragment.as_deref().unwrap_or("")
                );
                if reconstructed != "about:blank" {
                    if let Err(err) = self.validate_event_url(&reconstructed, "Page.frameNavigated")
                    {
                        self.set_terminal_error(err);
                        return Ok(());
                    }
                    if self
                        .state
                        .loader_conflicts(params.frame.loader_id.as_deref())
                    {
                        return Ok(());
                    }
                    self.state.document_generation = self.state.document_generation.wrapping_add(1);
                    if self.state.main_loader_id.is_none() {
                        self.state.main_loader_id =
                            params.frame.loader_id.filter(|id| !id.is_empty());
                    }
                    self.state.final_url = Some(reconstructed);
                }
            }
            "Page.navigatedWithinDocument" => {
                let Some(params) = parse_event_params::<NavigatedWithinDocumentParams>(raw) else {
                    return Ok(());
                };
                if self.state.main_frame_id.as_deref() != Some(params.frame_id.as_str()) {
                    return Ok(());
                }
                if let Err(err) =
                    self.validate_event_url(&params.url, "Page.navigatedWithinDocument")
                {
                    self.set_terminal_error(err);
                    return Ok(());
                }
                self.state.final_url = Some(params.url);
            }
            "Page.loadEventFired" => {
                self.state.load_fired = true;
            }
            "Network.loadingFailed" => {
                let Some(params) = parse_event_params::<LoadingFailedParams>(raw) else {
                    return Ok(());
                };
                self.state.xhr_get_requests.remove(&params.request_id);
                if self
                    .state
                    .main_request_id
                    .as_ref()
                    .or(self.state.main_loader_id.as_ref())
                    == Some(&params.request_id)
                    && self.state.terminal_error.is_none()
                {
                    let kind = if params.error_text == "net::ERR_BLOCKED_BY_CLIENT"
                        && self.state.blocked_any_interception
                    {
                        TransportErrorKind::RedirectBlocked
                    } else {
                        TransportErrorKind::LoadError
                    };
                    self.state.terminal_error = Some(TransportError::new(
                        kind,
                        format!("CDP document load failed: {}", params.error_text),
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn set_terminal_error(&mut self, err: anyhow::Error) {
        if self.state.terminal_error.is_none() {
            let te = err.downcast::<TransportError>().unwrap_or_else(|e| {
                TransportError::new(TransportErrorKind::RedirectBlocked, e.to_string())
            });
            self.state.terminal_error = Some(te);
        }
    }

    pub(super) async fn execute(&mut self, options: &CdpRenderOptions) -> Result<CdpRenderResult> {
        let needs_layout = options.reveal.is_explicit() || options.scroll_steps > 0;
        let auth_seed = self.auth_seed.clone();
        if let Some(ref auth) = auth_seed {
            // 1. Create a disposable BrowserContext so imported credentials never
            // touch the default browser profile or other tabs.
            let ctx_reply: CreateBrowserContextReply = self
                .call_auth_protocol_required(
                    "Target.createBrowserContext",
                    serde_json::json!({ "disposeOnDetach": true }),
                    false,
                )
                .await?;
            let ctx_id = ctx_reply.browser_context_id.trim().to_string();
            if ctx_id.is_empty() {
                return Err(cdp_err(
                    TransportErrorKind::ProtocolMismatch,
                    "Target.createBrowserContext returned an empty browserContextId",
                ));
            }
            self.created_browser_context_id = Some(ctx_id.clone());

            let created: CreateTargetReply = self
                .call_auth_protocol_required(
                    "Target.createTarget",
                    serde_json::json!({
                        "url": "about:blank",
                        "browserContextId": ctx_id,
                    }),
                    false,
                )
                .await?;
            self.created_target_id = Some(created.target_id.clone());

            // Verify target context ownership BEFORE sending any secrets.
            let target_info: TargetInfoReply = self
                .call_auth_protocol_required(
                    "Target.getTargetInfo",
                    serde_json::json!({ "targetId": created.target_id }),
                    false,
                )
                .await?;
            if target_info.target_info.browser_context_id.as_deref() != Some(ctx_id.as_str()) {
                return Err(cdp_err(
                    TransportErrorKind::ProtocolMismatch,
                    "created CDP target is not bound to disposable browserContextId",
                ));
            }

            let attached: AttachTargetReply = self
                .call_auth_protocol_required(
                    "Target.attachToTarget",
                    serde_json::json!({
                        "targetId": created.target_id,
                        "flatten": true
                    }),
                    false,
                )
                .await?;
            self.session_id = Some(attached.session_id);
            let _ = auth;
        } else if !self.is_page_endpoint {
            let mut create_params = serde_json::json!({ "url": "about:blank" });
            if let Ok(RpcCallOutcome::Ok(ctx)) = self
                .call_typed::<_, CreateBrowserContextReply>(
                    "Target.createBrowserContext",
                    serde_json::json!({ "disposeOnDetach": true }),
                    false,
                )
                .await
            {
                if !ctx.browser_context_id.is_empty() {
                    create_params["browserContextId"] =
                        serde_json::Value::String(ctx.browser_context_id.clone());
                    self.created_browser_context_id = Some(ctx.browser_context_id);
                }
            }
            // A browser without disposable contexts can create a target
            // just as the caller cancels. Keep the reply ID for teardown.
            self.pending_target = Some(self.next_id);
            // Only a definitive reply discharges pending ownership. A timeout
            // may leave a successful reply queued for teardown to read.
            let reply = self
                .call_typed::<_, CreateTargetReply>("Target.createTarget", create_params, false)
                .await?;
            self.pending_target = None;
            let created = match reply {
                RpcCallOutcome::Ok(created) => created,
                RpcCallOutcome::RpcErr(err) => {
                    return Err(rpc_failure_err(
                        "CDP Target.createTarget",
                        &err,
                        TransportErrorKind::LoadError,
                    ))
                }
            };
            self.created_target_id = Some(created.target_id.clone());

            let attached: AttachTargetReply = self
                .call_required(
                    "Target.attachToTarget",
                    serde_json::json!({
                        "targetId": created.target_id,
                        "flatten": true
                    }),
                    false,
                )
                .await?;
            self.session_id = Some(attached.session_id);
        } else if !needs_layout {
            let _ = self
                .call_best_effort(
                    "Kitesurf.setLayoutMode",
                    serde_json::json!({ "mode": "off" }),
                    false,
                )
                .await?;
        }

        // Initialize domains sequentially before Page.navigate.
        let _: EmptyReply = self
            .call_required("Page.enable", serde_json::json!({}), true)
            .await?;
        let _: EmptyReply = self
            .call_required("Network.enable", serde_json::json!({}), true)
            .await?;

        let frame_tree: FrameTreeReply = self
            .call_required("Page.getFrameTree", serde_json::json!({}), true)
            .await?;
        if frame_tree.frame_tree.frame.id.is_empty() {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "Page.getFrameTree returned an empty main frame id",
            )));
        }
        self.state.main_frame_id = Some(frame_tree.frame_tree.frame.id);

        let mut local_storage_script_id: Option<String> = None;
        if let Some(ref auth) = auth_seed {
            // Mandatory request + document-response interception and child-target containment.
            let _: EmptyReply = self
                .call_auth_protocol_required(
                    "Fetch.enable",
                    serde_json::json!({
                        "patterns": [
                            { "urlPattern": "*", "requestStage": "Request" },
                            { "urlPattern": "*", "resourceType": "Document", "requestStage": "Response" }
                        ]
                    }),
                    true,
                )
                .await?;
            let _: EmptyReply = self
                .call_auth_protocol_required(
                    "Target.setAutoAttach",
                    serde_json::json!({
                        "autoAttach": true,
                        "waitForDebuggerOnStart": true,
                        "flatten": true
                    }),
                    true,
                )
                .await?;

            // Seed pinned non-expired cookies eligible for authorized_origin into the disposable context.
            if !auth.cookies.is_empty() {
                let cdp_cookies: Vec<serde_json::Value> = auth
                    .cookies
                    .iter()
                    .map(|c| {
                        let mut obj = serde_json::Map::new();
                        obj.insert("name".to_string(), serde_json::json!(c.name));
                        obj.insert("value".to_string(), serde_json::json!(c.value.as_str()));
                        obj.insert("path".to_string(), serde_json::json!(c.path));
                        obj.insert("httpOnly".to_string(), serde_json::json!(c.http_only));
                        obj.insert("secure".to_string(), serde_json::json!(c.secure));
                        obj.insert(
                            "sameSite".to_string(),
                            serde_json::json!(c.same_site.as_cdp_str()),
                        );
                        if let Some(exp) = c.expires {
                            obj.insert("expires".to_string(), serde_json::json!(exp));
                        }
                        if c.host_only {
                            // Host-only cookie: omit `domain` and supply scoped `url`
                            // whose scheme matches `c.secure` so Chromium does not
                            // upgrade a non-secure host-only cookie.
                            let scheme = if c.secure { "https" } else { "http" };
                            let host_port = if c.domain == auth.authorized_origin.host()
                                && ((scheme == "https" && auth.authorized_origin.port() != 443)
                                    || (scheme == "http" && auth.authorized_origin.port() != 80))
                            {
                                format!("{}:{}", c.domain, auth.authorized_origin.port())
                            } else {
                                c.domain.clone()
                            };
                            obj.insert(
                                "url".to_string(),
                                serde_json::json!(format!("{scheme}://{host_port}{}", c.path)),
                            );
                        } else {
                            // Domain cookie: leading `.` tells Chromium NetworkHandler
                            // to store a domain-scoped cookie rather than host-only.
                            obj.insert(
                                "domain".to_string(),
                                serde_json::json!(format!(".{}", c.domain)),
                            );
                        }
                        serde_json::Value::Object(obj)
                    })
                    .collect();
                let _: EmptyReply = self
                    .call_auth_protocol_required(
                        "Network.setCookies",
                        serde_json::json!({ "cookies": cdp_cookies }),
                        true,
                    )
                    .await?;
            }

            // One-shot top-level localStorage bootstrap for the exact authorized origin.
            if !auth.local_storage.is_empty() {
                let script = build_cdp_local_storage_seed_script(
                    &auth.authorized_origin.serialized(),
                    &auth.local_storage,
                )?;
                let added: AddScriptOnNewDocumentReply = self
                    .call_auth_protocol_required(
                        "Page.addScriptToEvaluateOnNewDocument",
                        serde_json::json!({ "source": script }),
                        true,
                    )
                    .await?;
                local_storage_script_id = Some(added.identifier);
            }
        } else {
            let _ = self
                .call_best_effort(
                    "Fetch.enable",
                    serde_json::json!({
                        "patterns": [{ "urlPattern": "*", "requestStage": "Request" }]
                    }),
                    true,
                )
                .await?;
        }

        // Navigate and process events.
        let nav: NavigateReply = self
            .call_required(
                "Page.navigate",
                serde_json::json!({ "url": self.initial_target_url.as_str() }),
                true,
            )
            .await?;

        if let Some(err) = self.state.terminal_error.take() {
            return Err(anyhow::Error::new(err));
        }

        if let Some(err_text) = nav.error_text.filter(|s| !s.is_empty()) {
            let kind = if err_text == "net::ERR_BLOCKED_BY_CLIENT"
                || err_text == "net::ERR_BLOCKED_BY_RESPONSE"
                || err_text == "net::ERR_ACCESS_DENIED"
            {
                if self.state.blocked_any_interception {
                    TransportErrorKind::RedirectBlocked
                } else {
                    TransportErrorKind::LoadError
                }
            } else {
                TransportErrorKind::LoadError
            };
            return Err(anyhow::Error::new(TransportError::new(
                kind,
                format!("CDP navigation failed: {err_text}"),
            )));
        }

        // The navigation reply can precede or follow multiple request events.
        // It only supplies a missing identity and cannot revive an older loader.
        if self.state.main_request_id.is_none() && self.state.main_loader_id.is_none() {
            self.state.main_loader_id = nav.loader_id.filter(|id| !id.is_empty());
        }

        while !self.state.load_fired {
            if let Some(err) = self.state.terminal_error.take() {
                return Err(anyhow::Error::new(err));
            }
            if let Some(challenge) = self.definitive_header_challenge() {
                if let Some(script_id) = local_storage_script_id.take() {
                    self.remove_local_storage_script_best_effort(script_id)
                        .await;
                }
                return Err(challenge.into());
            }
            let _ = self.read_next_message(None, self.deadline).await?;
        }

        // Wait for any pending child-target close confirmations before continuing.
        while self
            .pending_replies
            .values()
            .any(|k| matches!(k, PendingReply::ChildTargetClose))
        {
            if let Some(err) = self.state.terminal_error.take() {
                return Err(anyhow::Error::new(err));
            }
            let _ = self.read_next_message(None, self.deadline).await?;
        }
        if let Some(err) = self.state.terminal_error.take() {
            return Err(anyhow::Error::new(err));
        }

        if let Some(challenge) = self.definitive_header_challenge() {
            if let Some(script_id) = local_storage_script_id.take() {
                self.remove_local_storage_script_best_effort(script_id)
                    .await;
            }
            return Err(challenge.into());
        }

        if let Some(script_id) = local_storage_script_id.take() {
            let _: EmptyReply = self
                .call_auth_protocol_required(
                    "Page.removeScriptToEvaluateOnNewDocument",
                    serde_json::json!({ "identifier": script_id }),
                    true,
                )
                .await?;
            if let Some(ref auth) = auth_seed {
                self.verify_local_storage_seeded(auth).await?;
            }
            if let Some(challenge) = self.definitive_header_challenge() {
                return Err(challenge.into());
            }
        }

        let max_bytes = if options.max_response_bytes > 0 {
            options.max_response_bytes
        } else {
            MAX_HTML_BYTES
        };

        if let Some(selector) = options.wait_for_selector.as_deref() {
            if let WaitForSelectorOutcome::EarlyGate(early_html) =
                self.wait_for_selector(selector, max_bytes).await?
            {
                return self.finish_render_result(early_html, BrowserCaptureMetadata::default());
            }
        }

        self.settle_page().await?;

        let mut outer_html = self.read_bounded_outer_html(max_bytes).await?;

        let mut capture_meta = BrowserCaptureMetadata::default();
        let needs_reveal_or_scroll = options.reveal.is_explicit() || options.scroll_steps > 0;
        let mut pre_parsed = None;
        if needs_reveal_or_scroll {
            let pre_state_final_url = self.state.final_url.clone();
            let pre_url = pre_state_final_url
                .as_deref()
                .unwrap_or_else(|| self.initial_target_url.as_str())
                .to_string();
            let skip_for_gate = self.has_challenge_or_block_gate(&outer_html, &mut pre_parsed);
            if !skip_for_gate {
                let remaining_ms = self
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64;
                let eval_js = build_cdp_reveal_eval_js(
                    options.reveal,
                    options.scroll_steps,
                    remaining_ms.clamp(200, 15_000),
                );
                let reply = self
                    .call_typed::<_, RuntimeEvaluateReply>(
                        "Runtime.evaluate",
                        serde_json::json!({
                            "expression": eval_js,
                            "returnByValue": true,
                            "awaitPromise": true
                        }),
                        true,
                    )
                    .await?;
                match reply {
                    RpcCallOutcome::Ok(eval_ok) => {
                        if let Some(ex) = eval_ok.exception_details {
                            capture_meta.reveal_warning =
                                Some(format!("reveal script exception: {}", ex.text));
                        } else if let Some(val) = eval_ok.result.value {
                            match serde_json::from_value::<RevealScriptOutcome>(val) {
                                Ok(outcome) => {
                                    let event_navigated = self
                                        .state
                                        .final_url
                                        .as_deref()
                                        .is_some_and(|u| origin_and_path_changed(&pre_url, u));
                                    if outcome.navigated || event_navigated {
                                        self.state.final_url = pre_state_final_url;
                                        capture_meta.reveal_warning =
                                            Some(outcome.warning.unwrap_or_else(|| {
                                                "aborted --reveal because a control triggered page navigation".to_string()
                                            }));
                                    } else {
                                        if !outcome.challenge_detected {
                                            capture_meta.revealed_panels = outcome.revealed_panels;
                                            capture_meta.reveal_capped |= outcome.reveal_capped;
                                            capture_meta.enforce_bounds();
                                        }
                                        capture_meta.scroll_steps_performed =
                                            outcome.scroll_steps_performed;
                                        capture_meta.reveal_warning = outcome.warning;
                                        outer_html =
                                            self.read_bounded_outer_html(max_bytes).await?;
                                    }
                                }
                                Err(err) => {
                                    capture_meta.reveal_warning =
                                        Some(format!("invalid reveal script payload: {err}"));
                                }
                            }
                        }
                    }
                    RpcCallOutcome::RpcErr(err) => {
                        if err.code == CDP_ERR_METHOD_NOT_FOUND {
                            return Err(rpc_failure_err(
                                "CDP Runtime.evaluate",
                                &err,
                                TransportErrorKind::ProtocolMismatch,
                            ));
                        }
                        capture_meta.reveal_warning = Some(format!(
                            "Runtime.evaluate failed ({}): {}",
                            err.code, err.message
                        ));
                    }
                }
            }
        }
        capture_meta.datasets = std::mem::take(&mut self.state.captured_datasets);

        self.finish_render_result(outer_html, capture_meta)
    }

    async fn remove_local_storage_script_best_effort(&mut self, script_id: String) {
        let _ = tokio::time::timeout(
            TEARDOWN_GRACE,
            self.call_best_effort(
                "Page.removeScriptToEvaluateOnNewDocument",
                serde_json::json!({ "identifier": script_id }),
                true,
            ),
        )
        .await;
    }

    fn definitive_header_challenge(&self) -> Option<ChallengeTransportError> {
        let status = self.state.status_code;
        let challenge = crate::classify::classify_definitive_challenge_headers(
            status,
            &self.state.diagnostics,
        )?;
        let final_url = self
            .state
            .final_url
            .clone()
            .unwrap_or_else(|| self.initial_target_url.to_string());
        Some(ChallengeTransportError {
            url: final_url,
            status,
            block_reason: challenge.block_reason(),
            reason: challenge.to_string(),
        })
    }

    fn classify_document_gate(
        &self,
        html: &str,
        parsed: &mut Option<crate::extract::ParsedHtml>,
    ) -> (ResponseClassification, bool) {
        let pre_url = self
            .state
            .final_url
            .as_deref()
            .unwrap_or_else(|| self.initial_target_url.as_str());
        let pre_status = if self.state.status_code == 0 {
            200
        } else {
            self.state.status_code
        };
        let pre_is_html = self
            .state
            .content_type
            .as_deref()
            .is_none_or(|c| is_html_content_type(Some(c)));
        let pre_class = classify_response_with_headers(
            pre_status,
            pre_is_html,
            Some(self.initial_target_url.as_str()),
            Some(pre_url),
            html,
            &self.state.diagnostics,
            parsed,
        );
        let interstitial = detect_interstitial_challenge_with_parsed(html, parsed).is_some();
        (pre_class, interstitial)
    }

    fn has_challenge_or_block_gate(
        &self,
        html: &str,
        parsed: &mut Option<crate::extract::ParsedHtml>,
    ) -> bool {
        let (pre_class, interstitial) = self.classify_document_gate(html, parsed);
        matches!(
            pre_class,
            ResponseClassification::Challenge { .. } | ResponseClassification::Blocked { .. }
        ) || interstitial
    }

    fn has_selector_wait_abort_gate(
        &self,
        html: &str,
        parsed: &mut Option<crate::extract::ParsedHtml>,
    ) -> bool {
        let (pre_class, interstitial) = self.classify_document_gate(html, parsed);
        interstitial
            || match pre_class {
                ResponseClassification::Challenge { .. }
                | ResponseClassification::Blocked { status: 400.., .. }
                | ResponseClassification::RateLimited { .. } => true,
                ResponseClassification::HttpError { .. }
                    if self.state.status_code >= 400 || self.state.status_code == 206 =>
                {
                    true
                }
                _ => false,
            }
    }

    fn finish_render_result(
        &self,
        html: String,
        capture_meta: BrowserCaptureMetadata,
    ) -> Result<CdpRenderResult> {
        if let Some(challenge) = self.definitive_header_challenge() {
            return Err(challenge.into());
        }
        let final_url = self
            .state
            .final_url
            .clone()
            .unwrap_or_else(|| self.initial_target_url.to_string());

        Ok(CdpRenderResult {
            html,
            final_url,
            status_code: self.state.status_code,
            content_type: self.state.content_type.clone(),
            link_header: self.state.link_header.clone(),
            diagnostics: self.state.diagnostics.clone(),
            capture_meta,
        })
    }

    async fn call_best_effort<P: Serialize>(
        &mut self,
        method: &str,
        params: P,
        use_session: bool,
    ) -> Result<bool> {
        match self
            .call_typed::<_, serde_json::Value>(method, params, use_session)
            .await?
        {
            RpcCallOutcome::Ok(_) => Ok(true),
            RpcCallOutcome::RpcErr(err) => {
                if err.code == CDP_ERR_METHOD_NOT_FOUND {
                    Ok(false)
                } else {
                    crate::log::debug!(
                        "CDP best-effort method {method} returned error ({}): {}",
                        err.code,
                        err.message
                    );
                    Ok(false)
                }
            }
        }
    }

    async fn wait_for_selector(
        &mut self,
        selector: &str,
        max_bytes: usize,
    ) -> Result<WaitForSelectorOutcome> {
        let mut last_gate_check: Option<(Instant, u64)> = None;
        loop {
            if let Some(challenge) = self.definitive_header_challenge() {
                return Err(challenge.into());
            }

            let doc_reply = self
                .call_typed::<_, GetDocumentReply>(
                    "DOM.getDocument",
                    serde_json::json!({ "depth": 0 }),
                    true,
                )
                .await?;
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
                        true,
                    )
                    .await?;
                match query_reply {
                    RpcCallOutcome::Ok(res) => {
                        if let Some(err_msg) = res.error.filter(|s| !s.is_empty()) {
                            return Err(cdp_err(
                                TransportErrorKind::InvalidSelector,
                                format!("invalid CSS selector {selector:?}: {err_msg}"),
                            ));
                        }
                        if res.node_id > 0 {
                            return Ok(WaitForSelectorOutcome::Matched);
                        }
                        // Selector is not present yet: inspect the document on the first miss,
                        // after any main-document navigation/replacement, or at a bounded throttle
                        // so delayed verification interstitials fail fast without burning the deadline.
                        let now = Instant::now();
                        let doc_gen = self.state.document_generation;
                        let should_check = match last_gate_check {
                            None => true,
                            Some((checked_at, checked_gen)) => {
                                checked_gen != doc_gen
                                    || now.saturating_duration_since(checked_at)
                                        >= EARLY_GATE_RECHECK_INTERVAL
                            }
                        };
                        if should_check {
                            match self
                                .call_typed::<_, OuterHtmlReply>(
                                    "DOM.getOuterHTML",
                                    serde_json::json!({ "nodeId": root_id }),
                                    true,
                                )
                                .await?
                            {
                                RpcCallOutcome::Ok(reply) => {
                                    last_gate_check =
                                        Some((Instant::now(), self.state.document_generation));
                                    if reply.outer_html.len() > max_bytes {
                                        return Err(anyhow::Error::new(ResponseTooLargeError {
                                            limit_bytes: max_bytes,
                                        }));
                                    }
                                    if let Some(challenge) = self.definitive_header_challenge() {
                                        return Err(challenge.into());
                                    }
                                    let mut pre_parsed = None;
                                    if self.has_selector_wait_abort_gate(
                                        &reply.outer_html,
                                        &mut pre_parsed,
                                    ) {
                                        return Ok(WaitForSelectorOutcome::EarlyGate(
                                            reply.outer_html,
                                        ));
                                    }
                                }
                                RpcCallOutcome::RpcErr(err) if err.code == CDP_ERR_SERVER_ERROR => {
                                    last_gate_check = None;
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
                    }
                    RpcCallOutcome::RpcErr(err) if err.code == CDP_ERR_SERVER_ERROR => {
                        if !super::selector::is_valid_css_selector(selector) {
                            return Err(cdp_err(
                                TransportErrorKind::InvalidSelector,
                                format!("invalid CSS selector {selector:?}: {}", err.message),
                            ));
                        }
                        // Disambiguate a transient stale `root_id` (document replacement) from a
                        // browser-rejected selector structurally without message string sniffing:
                        // probe the same `root_id` with universal selector `"*"`. If `"*"` succeeds
                        // on `root_id`, the node is live and `selector` itself is invalid.
                        if selector != "*" {
                            let probe = self
                                .call_typed::<_, QuerySelectorReply>(
                                    "DOM.querySelector",
                                    serde_json::json!({ "nodeId": root_id, "selector": "*" }),
                                    true,
                                )
                                .await?;
                            if matches!(probe, RpcCallOutcome::Ok(res) if res.error.as_deref().unwrap_or("").is_empty())
                            {
                                return Err(cdp_err(
                                    TransportErrorKind::InvalidSelector,
                                    format!("invalid CSS selector {selector:?}: {}", err.message),
                                ));
                            }
                        }
                        // Stale node id during document replacement; invalidate early gate cache
                        // and retry DOM.getDocument next tick.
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
                        self.initial_target_url
                    ),
                ));
            }
            self.pump_until(Instant::now() + SELECTOR_POLL_INTERVAL)
                .await?;
        }
    }

    async fn settle_page(&mut self) -> Result<()> {
        let params = match &self.created_target_id {
            Some(tid) => serde_json::json!({ "targetId": tid }),
            _ => serde_json::json!({}),
        };

        let first = self
            .call_typed::<_, PageStateReply>("Kitesurf.getPageState", params.clone(), true)
            .await?;
        let mut last_seq = match first {
            RpcCallOutcome::Ok(reply)
                if reply.error.as_deref().is_none_or(str::is_empty) && reply.seq.is_some() =>
            {
                reply.seq.expect("checked is_some")
            }
            _ => {
                self.pump_until(Instant::now() + PAGE_STATE_FALLBACK_SETTLE)
                    .await?;
                return Ok(());
            }
        };

        let settle_deadline = self.deadline.min(Instant::now() + PAGE_STATE_MAX_WAIT);
        let mut unchanged_ticks = 0usize;
        while Instant::now() < settle_deadline {
            let next_tick = settle_deadline.min(Instant::now() + PAGE_STATE_POLL_INTERVAL);
            self.pump_until(next_tick).await?;
            if Instant::now() >= settle_deadline {
                break;
            }
            match self
                .call_typed::<_, PageStateReply>("Kitesurf.getPageState", params.clone(), true)
                .await?
            {
                RpcCallOutcome::Ok(reply)
                    if reply.error.as_deref().is_none_or(str::is_empty) && reply.seq.is_some() =>
                {
                    let seq = reply.seq.expect("checked is_some");
                    if seq == last_seq {
                        unchanged_ticks += 1;
                        if unchanged_ticks >= 2 {
                            break;
                        }
                    } else {
                        last_seq = seq;
                        unchanged_ticks = 0;
                    }
                }
                _ => break,
            }
        }
        Ok(())
    }

    async fn read_bounded_outer_html(&mut self, max_bytes: usize) -> Result<String> {
        let html = self.read_outer_html(max_bytes).await?;
        if html.len() > max_bytes {
            return Err(anyhow::Error::new(ResponseTooLargeError {
                limit_bytes: max_bytes,
            }));
        }
        Ok(html)
    }

    async fn read_outer_html(&mut self, max_bytes: usize) -> Result<String> {
        let mut outer_html = None;
        for attempt in 0..2 {
            let doc: GetDocumentReply = self
                .call_required("DOM.getDocument", serde_json::json!({ "depth": 0 }), true)
                .await?;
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
                    true,
                )
                .await?
            {
                RpcCallOutcome::Ok(reply) => {
                    outer_html = Some(reply.outer_html);
                    break;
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
        let outer_html = outer_html.ok_or_else(|| {
            cdp_err(
                TransportErrorKind::LoadError,
                "DOM.getOuterHTML failed after retry",
            )
        })?;
        // Only run Shadow DOM serialization when the page contains custom elements,
        // avoiding extra RPC round trips on standard light-DOM pages.
        if contains_custom_element_tag(&outer_html) {
            let eval_js = build_cdp_shadow_dom_serialize_script(max_bytes);
            if let Ok(RpcCallOutcome::Ok(reply)) = self
                .call_typed::<_, RuntimeEvaluateReply>(
                    "Runtime.evaluate",
                    serde_json::json!({
                        "expression": eval_js,
                        "returnByValue": true,
                    }),
                    true,
                )
                .await
            {
                if reply.exception_details.is_none() {
                    if let Some(serde_json::Value::String(serialized)) = reply.result.value {
                        if !serialized.is_empty() {
                            return Ok(serialized);
                        }
                    }
                }
            }
        }
        Ok(outer_html)
    }

    async fn call_auth_protocol_required<P: Serialize, R: for<'de> Deserialize<'de>>(
        &mut self,
        method: &str,
        params: P,
        use_session: bool,
    ) -> Result<R> {
        match self.call_typed(method, params, use_session).await? {
            RpcCallOutcome::Ok(r) => Ok(r),
            RpcCallOutcome::RpcErr(err) => Err(rpc_failure_err(
                &format!("CDP {method}"),
                &err,
                TransportErrorKind::ProtocolMismatch,
            )),
        }
    }

    async fn verify_local_storage_seeded(&mut self, auth: &CdpAuthSeed) -> Result<()> {
        let verify_js =
            build_cdp_local_storage_verify_script(&auth.authorized_origin.serialized())?;
        let eval: RuntimeEvaluateReply = self
            .call_required(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": verify_js,
                    "returnByValue": true,
                }),
                true,
            )
            .await?;
        if eval.exception_details.is_some()
            || eval.result.value != Some(serde_json::Value::Bool(true))
        {
            return Err(cdp_err(
                TransportErrorKind::LoadError,
                "authenticated CDP localStorage seeding verification failed",
            ));
        }
        Ok(())
    }

    async fn take_owned_target(&mut self, deadline: Instant) -> Option<String> {
        if let Some(target) = self.created_target_id.take() {
            return Some(target);
        }
        let id = self.pending_target.take()?;
        let raw = self.read_until_reply(id, deadline).await.ok()?;
        let reply: RpcEnvelope<CreateTargetReply> = serde_json::from_str(&raw).ok()?;
        if reply.error.is_some() {
            return None;
        }
        let id = reply.result?.target_id;
        (!id.trim().is_empty()).then_some(id)
    }

    pub(super) async fn teardown(&mut self) -> Result<()> {
        if self.ws_broken {
            return Ok(());
        }
        let teardown_deadline = Instant::now() + TEARDOWN_GRACE;
        let mut disposal_error: Option<anyhow::Error> = None;
        if let Some(ctx_id) = self.created_browser_context_id.take() {
            // Disposing the browser context atomically closes all targets and
            // destroys its isolated cookies and storage; confirm the RPC reply.
            self.created_target_id = None;
            let id = self.alloc_id();
            match self
                .send_raw(
                    id,
                    "Target.disposeBrowserContext",
                    serde_json::json!({ "browserContextId": ctx_id }),
                    None,
                    teardown_deadline,
                )
                .await
            {
                Ok(()) => match self.read_until_reply(id, teardown_deadline).await {
                    Ok(reply_raw) => {
                        let ok = serde_json::from_str::<RpcEnvelope<serde_json::Value>>(&reply_raw)
                            .ok()
                            .is_some_and(|env| env.error.is_none());
                        if !ok {
                            disposal_error = Some(cdp_err(
                                TransportErrorKind::ProtocolMismatch,
                                "Target.disposeBrowserContext returned an RPC error",
                            ));
                        }
                    }
                    Err(err) => {
                        disposal_error = Some(err);
                    }
                },
                Err(err) => {
                    disposal_error = Some(err);
                }
            }
        } else if let Some(tid) = self.take_owned_target(teardown_deadline).await {
            let id = self.alloc_id();
            if self
                .send_raw(
                    id,
                    "Target.closeTarget",
                    serde_json::json!({ "targetId": tid }),
                    None,
                    teardown_deadline,
                )
                .await
                .is_ok()
            {
                let _ = self.read_until_reply(id, teardown_deadline).await;
            }
        }
        let _ = tokio::time::timeout_at(teardown_deadline, self.ws.close()).await;
        if let Some(err) = disposal_error {
            return Err(err);
        }
        Ok(())
    }
}

fn contains_custom_element_tag(html: &str) -> bool {
    let bytes = html.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'<' && bytes[i + 1].is_ascii_alphabetic() {
            let mut j = i + 2;
            let mut has_hyphen = false;
            while j < bytes.len() {
                let b = bytes[j];
                if b == b'-' {
                    has_hyphen = true;
                } else if !b.is_ascii_alphanumeric() && b != b'_' {
                    break;
                }
                j += 1;
            }
            if has_hyphen
                && j < bytes.len()
                && (bytes[j].is_ascii_whitespace() || bytes[j] == b'>' || bytes[j] == b'/')
            {
                return true;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

fn build_cdp_shadow_dom_serialize_script(max_bytes: usize) -> String {
    format!(
        r#"(() => {{
            const docEl = document.documentElement;
            if (!docEl || typeof document.createTreeWalker !== 'function' || typeof NodeFilter === 'undefined') return null;
            let hasShadow = false;
            try {{
                const tw = document.createTreeWalker(docEl, NodeFilter.SHOW_ELEMENT);
                let n = tw.currentNode;
                while (n) {{ if (n.shadowRoot) {{ hasShadow = true; break; }} n = tw.nextNode(); }}
            }} catch (_) {{ return null; }}
            if (!hasShadow) return null;
            const VOID = new Set(['AREA','BASE','BR','COL','EMBED','HR','IMG','INPUT','LINK','META','PARAM','SOURCE','TRACK','WBR']);
            const RAW = new Set(['SCRIPT','STYLE','XMP','IFRAME','NOEMBED','NOFRAMES','PLAINTEXT','TEXTAREA','TITLE']);
            const escText = (s) => String(s).replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;');
            const escAttr = (s) => escText(s).replace(/"/g,'&quot;');
            const maxBytes = {max_bytes};
            const chunks = [];
            let estBytes = 0, roots = 0, tooLarge = false;
            const push = (s) => {{
                if (tooLarge || !s) return;
                estBytes += s.length;
                if (estBytes > maxBytes) {{ tooLarge = true; return; }}
                chunks.push(s);
            }};
            const ser = (node, depth) => {{
                if (tooLarge || !node) return;
                if (node.nodeType === 3) {{
                    const p = node.parentElement && node.parentElement.tagName;
                    const v = node.nodeValue || '';
                    push((p && RAW.has(p.toUpperCase())) ? v : escText(v));
                    return;
                }}
                if (node.nodeType !== 1) return;
                const up = (node.tagName || '').toUpperCase();
                if (!up || (up === 'STYLE' && depth > 0)) return;
                const tag = up.toLowerCase();
                let open = '<' + tag;
                for (let i = 0; i < node.attributes.length; i++) {{
                    const a = node.attributes[i];
                    open += ' ' + a.name + '="' + escAttr(a.value) + '"';
                }}
                open += '>';
                push(open);
                if (VOID.has(up)) return;
                if (up === 'TEMPLATE' && node.content) {{
                    for (let tc = node.content.firstChild; tc && !tooLarge; tc = tc.nextSibling) ser(tc, depth);
                    push('</template>');
                    return;
                }}
                if (node.shadowRoot && roots < 512 && depth < 12) {{
                    roots++;
                    push('<template shadowrootmode="open">');
                    for (let sc = node.shadowRoot.firstChild; sc && !tooLarge; sc = sc.nextSibling) ser(sc, depth + 1);
                    push('</template>');
                }}
                for (let c = node.firstChild; c && !tooLarge; c = c.nextSibling) ser(c, depth);
                push('</' + tag + '>');
            }};
            ser(docEl, 0);
            if (tooLarge) return null;
            return chunks.join('');
        }})()"#
    )
}

fn encode_origin_and_storage_entries(
    expected_origin: &str,
    entries: &[(String, SecretString)],
) -> Result<(String, String)> {
    let origin_json = serde_json::to_string(expected_origin)
        .map_err(|_| cdp_err(TransportErrorKind::LoadError, "failed to encode origin"))?;
    let pairs: Vec<(&str, &str)> = entries
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let pairs_json = serde_json::to_string(&pairs).map_err(|_| {
        cdp_err(
            TransportErrorKind::LoadError,
            "failed to encode localStorage",
        )
    })?;
    Ok((origin_json, pairs_json))
}

fn build_cdp_local_storage_seed_script(
    expected_origin: &str,
    entries: &[(String, SecretString)],
) -> Result<String> {
    let (origin_json, pairs_json) = encode_origin_and_storage_entries(expected_origin, entries)?;
    Ok(format!(
        "(() => {{\
            if (window !== window.top) return;\
            if (location.origin !== {origin_json} || location.origin === 'null') return;\
            try {{\
                if (window.sessionStorage.getItem('__pleb_ls_seeded') === '1') return;\
                for (const [k, v] of {pairs_json}) {{\
                    window.localStorage.setItem(k, v);\
                    if (window.localStorage.getItem(k) !== v) {{\
                        window.sessionStorage.setItem('__pleb_ls_seeded', 'err');\
                        return;\
                    }}\
                }}\
                window.sessionStorage.setItem('__pleb_ls_seeded', '1');\
            }} catch (_) {{\
                try {{ window.sessionStorage.setItem('__pleb_ls_seeded', 'err'); }} catch (__) {{}}\
            }}\
        }})();"
    ))
}

fn build_cdp_local_storage_verify_script(expected_origin: &str) -> Result<String> {
    let origin_json = serde_json::to_string(expected_origin)
        .map_err(|_| cdp_err(TransportErrorKind::LoadError, "failed to encode origin"))?;
    Ok(format!(
        "(() => {{\
            try {{\
                return window === window.top && location.origin === {origin_json} && window.sessionStorage.getItem('__pleb_ls_seeded') === '1';\
            }} catch (_) {{ return false; }}\
        }})()"
    ))
}

#[cfg(test)]
mod tests {
    use super::super::ws::{accept_server_with_headers, WsMessage};
    use crate::context::{RuntimeConfig, RuntimeContext};
    use crate::fetch::{fetch_document, FetchError, FetchOptions};
    use crate::policy::RenderMode;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::net::TcpListener;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn document_identity_uses_the_request_and_loader_independently() {
        let mut state = super::SessionEventState {
            main_frame_id: Some("main".into()),
            final_url: Some("https://example.com/old".into()),
            status_code: 503,
            content_type: Some("text/plain".into()),
            link_header: Some("</old>".into()),
            load_fired: true,
            ..Default::default()
        };
        state.diagnostics.capture_header("Server", "old");
        state.begin_document("request".into(), Some("loader".into()));
        assert!(state.final_url.is_none());
        assert_eq!(state.status_code, 0);
        assert!(state.content_type.is_none() && state.link_header.is_none());
        assert!(state.diagnostics.is_empty() && !state.load_fired);

        let mut response: super::ResponseReceivedParams = serde_json::from_value(json!({
            "type":"Document", "requestId":"request", "loaderId":"loader",
            "response":{"url":"https://example.com/new","status":200}
        }))
        .unwrap();
        use super::DocumentResponse::{ConflictingIdentity, Current, Other};
        assert_eq!(state.document_response(&response), Current, "frame omitted");
        response.loader_id = None;
        assert_eq!(state.document_response(&response), Current, "request alone");
        response.frame_id = Some("child".into());
        assert_eq!(state.document_response(&response), ConflictingIdentity);

        state.main_request_id = None;
        response.frame_id = None;
        assert_eq!(
            state.document_response(&response),
            Other,
            "no matching identity"
        );
        response.loader_id = Some("loader".into());
        assert_eq!(state.document_response(&response), Current, "loader alone");
        response.frame_id = Some("main".into());
        response.loader_id = Some("retired".into());
        assert_eq!(state.document_response(&response), ConflictingIdentity);
    }

    /// A browser that asks to open `target` during a navigation, and what pleb answers.
    async fn answer_to_navigation(target: &'static str) -> (String, Result<(), FetchError>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let answer = Arc::new(Mutex::new(String::new()));
        let seen = Arc::clone(&answer);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let Ok(mut ws) = accept_server_with_headers(stream, |_, _| Ok(())).await else {
                    continue;
                };
                while let Ok(Some(WsMessage::Text(text))) = ws.recv().await {
                    let call: serde_json::Value = serde_json::from_str(&text).unwrap();
                    let method = call["method"].as_str().unwrap_or("");
                    let mut events = Vec::new();
                    let result = match method {
                        "Target.createTarget" => json!({ "targetId": "t" }),
                        "Target.attachToTarget" => json!({ "sessionId": "s" }),
                        "Target.closeTarget" => json!({ "success": true }),
                        "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "mf" } } }),
                        "Page.navigate" => {
                            events.push(json!({
                                "method": "Fetch.requestPaused",
                                "params": {
                                    "requestId": "p",
                                    "frameId": "mf",
                                    "resourceType": "Document",
                                    "request": { "url": target, "method": "GET" }
                                }
                            }));
                            json!({ "frameId": "mf", "loaderId": "l" })
                        }
                        "Fetch.continueRequest" | "Fetch.failRequest" => {
                            *seen.lock().unwrap() = method.to_string();
                            events.push(json!({
                                "method": "Network.responseReceived",
                                "params": {
                                    "requestId": "l",
                                    "frameId": "mf",
                                    "type": "Document",
                                    "response": {
                                        "url": "http://public-b.lookup.test/",
                                        "status": 200,
                                        "mimeType": "text/html",
                                        "headers": {}
                                    }
                                }
                            }));
                            events.push(json!({ "method": "Page.loadEventFired", "params": {} }));
                            json!({})
                        }
                        "DOM.getDocument" => json!({ "root": { "nodeId": 7 } }),
                        "DOM.getOuterHTML" => json!({
                            "outerHTML": "<html><body><main><h1>Page</h1><p>Some text.</p></main></body></html>"
                        }),
                        _ => json!({}),
                    };
                    events.push(json!({ "id": call["id"], "result": result }));
                    for mut message in events {
                        if !call["sessionId"].is_null() {
                            message["sessionId"] = call["sessionId"].clone();
                        }
                        if ws.send(WsMessage::Text(message.to_string())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let state_dir =
            std::path::PathBuf::from(format!("/tmp/pleb-t-{}-cdp-name-{seq}", std::process::id()));
        std::fs::create_dir_all(&state_dir).unwrap();
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            cdp_url: Some(format!("ws://{addr}/devtools/browser")),
            timeout: Duration::from_secs(5),
            cdp_timeout: Duration::from_secs(5),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap();
        let result = fetch_document(
            &ctx,
            "http://public-a.lookup.test/",
            &FetchOptions {
                render: RenderMode::Cdp,
                ..Default::default()
            },
        )
        .await
        .map(drop);
        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
        let answer = answer.lock().unwrap().clone();
        (answer, result)
    }

    #[tokio::test]
    async fn cdp_navigation_to_a_name_is_allowed_only_where_it_may_lead() {
        let (answer, result) = answer_to_navigation("http://public-b.lookup.test/").await;
        assert_eq!(answer, "Fetch.continueRequest");
        result.unwrap();

        let (answer, result) = answer_to_navigation("http://loopback-b.lookup.test/").await;
        assert_eq!(answer, "Fetch.failRequest");
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("local or private address"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn navigating_cdp_wait_for_selector_fails_fast_on_200_verification_interstitial() {
        let mode = Arc::new(Mutex::new("challenge"));
        let query_calls = Arc::new(AtomicU64::new(0));
        let outer_html_calls = Arc::new(AtomicU64::new(0));
        let mode_bg = Arc::clone(&mode);
        let query_bg = Arc::clone(&query_calls);
        let outer_bg = Arc::clone(&outer_html_calls);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let mode = Arc::clone(&mode_bg);
                let query_calls = Arc::clone(&query_bg);
                let outer_html_calls = Arc::clone(&outer_bg);
                tokio::spawn(async move {
                    let Ok(mut ws) = accept_server_with_headers(stream, |_, _| Ok(())).await else {
                        return;
                    };
                    let mut hydrated = false;
                    let mut replaced_with_challenge = false;
                    let mut conn_queries = 0u64;
                    let mut conn_doc_id = 7i64;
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
                                let rpc_err = |code: i64, message: &str| {
                                    let mut obj = json!({
                                        "id": id,
                                        "error": { "code": code, "message": message }
                                    });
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
                                let current = *mode.lock().unwrap();
                                let messages = match method {
                                    "Target.createTarget" => {
                                        vec![reply(json!({ "targetId": "t-early" }))]
                                    }
                                    "Target.attachToTarget" => {
                                        vec![reply(json!({ "sessionId": "s-early" }))]
                                    }
                                    "Target.closeTarget" | "Page.enable" | "Network.enable"
                                    | "Fetch.enable" => vec![reply(json!({}))],
                                    "Page.getFrameTree" => vec![reply(
                                        json!({ "frameTree": { "frame": { "id": "mf" } } }),
                                    )],
                                    "Page.navigate" => {
                                        let (status, headers) = match current {
                                            "waf_202" => (
                                                202,
                                                json!({
                                                    "Content-Type": "text/html; charset=utf-8",
                                                    "x-amzn-waf-action": "challenge"
                                                }),
                                            ),
                                            "rate_limit_429" => (
                                                429,
                                                json!({
                                                    "Content-Type": "text/html; charset=utf-8",
                                                    "Retry-After": "60"
                                                }),
                                            ),
                                            "not_found_404" => (
                                                404,
                                                json!({
                                                    "Content-Type": "text/html; charset=utf-8"
                                                }),
                                            ),
                                            _ => (
                                                200,
                                                json!({
                                                    "Content-Type": "text/html; charset=utf-8"
                                                }),
                                            ),
                                        };
                                        vec![
                                            event(
                                                "Network.responseReceived",
                                                json!({
                                                    "requestId": "req-1",
                                                    "frameId": "mf",
                                                    "type": "Document",
                                                    "response": {
                                                        "url": "https://verify.example.com/article",
                                                        "status": status,
                                                        "mimeType": "text/html",
                                                        "headers": headers
                                                    }
                                                }),
                                            ),
                                            reply(json!({ "frameId": "mf", "loaderId": "req-1" })),
                                            event("Page.loadEventFired", json!({})),
                                        ]
                                    }
                                    "Kitesurf.getPageState" => vec![reply(json!({ "seq": 1 }))],
                                    "DOM.getDocument" => {
                                        vec![reply(json!({ "root": { "nodeId": conn_doc_id } }))]
                                    }
                                    "DOM.getOuterHTML" => {
                                        outer_html_calls.fetch_add(1, Ordering::SeqCst);
                                        let html = match current {
                                            "challenge" => "<html><head><title>Verify you are human</title></head><body><main><p>Verify you are human. Complete the challenge below.</p></main></body></html>",
                                            "waf_202" => "",
                                            "rate_limit_429" => "<html><head><title>Too Many Requests</title></head><body><main><h1>429 Too Many Requests</h1><p>Please retry later.</p></main></body></html>",
                                            "not_found_404" => "<html><head><title>Not Found</title></head><body><main><h1>404 Not Found</h1><p>No such article.</p></main></body></html>",
                                            "immediate_match" => "<html><head><title>Ready</title></head><body><main><article id=\"article\"><h1>Ready</h1><p>Already present on initial load.</p></article></main></body></html>",
                                            "login_then_dashboard" if hydrated => "<html><head><title>Dashboard</title></head><body><main><div class=\"dashboard\"><h1>Dashboard</h1><p>Full hydrated dashboard metrics and reports.</p></div></main></body></html>",
                                            "login_then_dashboard" => "<html><head><title>Sign in</title></head><body><main><h1>Sign in</h1><form action=\"/login\"><label>Email<input type=\"email\" name=\"email\"></label><label>Password<input type=\"password\" name=\"password\"></label><button type=\"submit\">Log in</button></form></main></body></html>",
                                            "soft_404_then_article" if hydrated => "<html><head><title>Hydrated Article</title></head><body><main><article id=\"article\"><h1>Hydrated Article</h1><p>Hydrated after temporary soft-404 title.</p></article></main></body></html>",
                                            "soft_404_then_article" => "<html><head><title>Page not found</title></head><body><main><p>Page not found</p></main></body></html>",
                                            "spa_then_interstitial" | "spa_stale_then_interstitial" if replaced_with_challenge => "<html><head><title>Verify you are human</title></head><body><main><p>Verify you are human. Complete the challenge below.</p></main></body></html>",
                                            "spa" if hydrated => "<html><head><title>Hydrated Article</title></head><body><main><article id=\"article\"><h1>Hydrated Article</h1><p>Full article body rendered after SPA hydration.</p></article></main></body></html>",
                                            _ => "<html><body><div id=\"root\"></div><script>/* hydrating */</script></body></html>",
                                        };
                                        vec![reply(json!({ "outerHTML": html }))]
                                    }
                                    "DOM.querySelector" => {
                                        let selector =
                                            val["params"]["selector"].as_str().unwrap_or("");
                                        query_calls.fetch_add(1, Ordering::SeqCst);
                                        match current {
                                            "immediate_match" => {
                                                vec![reply(json!({ "nodeId": 42 }))]
                                            }
                                            "spa"
                                            | "login_then_dashboard"
                                            | "soft_404_then_article" => {
                                                let n = conn_queries;
                                                conn_queries += 1;
                                                if n >= 1 {
                                                    hydrated = true;
                                                    vec![reply(json!({ "nodeId": 42 }))]
                                                } else {
                                                    vec![reply(json!({ "nodeId": 0 }))]
                                                }
                                            }
                                            "spa_then_interstitial" => {
                                                let n = conn_queries;
                                                conn_queries += 1;
                                                if n >= 1 {
                                                    replaced_with_challenge = true;
                                                }
                                                vec![reply(json!({ "nodeId": 0 }))]
                                            }
                                            "spa_stale_then_interstitial" => {
                                                if selector == "*" {
                                                    // Confirm root node is stale (document replaced).
                                                    vec![rpc_err(
                                                        -32000,
                                                        "Could not find node with given id",
                                                    )]
                                                } else {
                                                    let n = conn_queries;
                                                    conn_queries += 1;
                                                    if n == 1 {
                                                        conn_doc_id = 8;
                                                        replaced_with_challenge = true;
                                                        vec![rpc_err(
                                                            -32000,
                                                            "Could not find node with given id",
                                                        )]
                                                    } else {
                                                        vec![reply(json!({ "nodeId": 0 }))]
                                                    }
                                                }
                                            }
                                            _ => vec![reply(json!({ "nodeId": 0 }))],
                                        }
                                    }
                                    _ => vec![rpc_err(-32601, "Method not found")],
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

        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-cdp-early-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            cdp_url: Some(format!("ws://{addr}/devtools/browser")),
            timeout: Duration::from_secs(10),
            cdp_timeout: Duration::from_secs(10),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap();

        // 1. 200 verification interstitial with --wait-for-selector '#article' fails fast with Challenge (exit 2).
        let started = std::time::Instant::now();
        let err = fetch_document(
            &ctx,
            "https://verify.example.com/article",
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("200 verification interstitial must fail fast with Challenge");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "challenge must not burn selector timeout (elapsed={:?})",
            started.elapsed()
        );
        assert_eq!(
            query_calls.load(Ordering::SeqCst),
            1,
            "querySelector runs once before the early challenge gate short-circuits"
        );
        assert!(
            matches!(err, FetchError::Challenge { status: 200, .. }),
            "expected Challenge(status=200), got {err:?}"
        );
        assert_eq!(err.exit_code(), 2);

        // 2. When selector is already present, wait_for_selector matches on tick 1 with zero extra DOM.getOuterHTML.
        *mode.lock().unwrap() = "immediate_match";
        query_calls.store(0, Ordering::SeqCst);
        outer_html_calls.store(0, Ordering::SeqCst);
        let immediate = fetch_document(
            &ctx,
            "https://verify.example.com/article",
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("immediate selector match should succeed");
        assert!(immediate
            .content
            .contains("Already present on initial load."));
        assert_eq!(query_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            outer_html_calls.load(Ordering::SeqCst),
            1,
            "only final post-settle DOM.getOuterHTML should run when selector already matches"
        );

        // 3. Inverse: SPA loading shell still waits for '#article' and refreshes outerHTML after match.
        *mode.lock().unwrap() = "spa";
        query_calls.store(0, Ordering::SeqCst);
        let ok = fetch_document(
            &ctx,
            "https://verify.example.com/article",
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("SPA loading shell must wait for selector and succeed");
        assert!(ok
            .content
            .contains("Full article body rendered after SPA hydration."));
        assert!(query_calls.load(Ordering::SeqCst) >= 2);

        // 4. Initial status-200 login form hydrating to `.dashboard` succeeds under `--wait-for-selector '.dashboard'`.
        *mode.lock().unwrap() = "login_then_dashboard";
        query_calls.store(0, Ordering::SeqCst);
        let dashboard = fetch_document(
            &ctx,
            "https://verify.example.com/article",
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some(".dashboard".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("status-200 login form hydrating to .dashboard must not abort early");
        assert!(dashboard
            .content
            .contains("Full hydrated dashboard metrics and reports."));
        assert!(query_calls.load(Ordering::SeqCst) >= 2);

        // 4b. Initial HTTP-200 SPA shell with temporary soft-404 `<title>Page not found</title>`
        //     hydrates cleanly under `--wait-for-selector '#article'` instead of aborting prematurely.
        assert_eq!(
            crate::classify::classify_response(
                200,
                true,
                "<html><head><title>Page not found</title></head><body><main><p>Page not found</p></main></body></html>",
            ),
            crate::classify::ResponseClassification::HttpError { status: 404 }
        );
        *mode.lock().unwrap() = "soft_404_then_article";
        query_calls.store(0, Ordering::SeqCst);
        let soft_404_hydrated = fetch_document(
            &ctx,
            "https://verify.example.com/article",
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("HTTP-200 soft-404 SPA shell hydrating to #article must not abort early");
        assert!(soft_404_hydrated
            .content
            .contains("Hydrated after temporary soft-404 title."));
        assert!(query_calls.load(Ordering::SeqCst) >= 2);

        // 5a. Initial SPA shell replaced in-place by verification interstitial returns Challenge via bounded recheck.
        *mode.lock().unwrap() = "spa_then_interstitial";
        let started = std::time::Instant::now();
        let err = fetch_document(
            &ctx,
            "https://verify.example.com/article",
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("in-place verification interstitial replacing SPA shell must return Challenge");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "throttled recheck must catch delayed interstitial well before 10s deadline (elapsed={:?})",
            started.elapsed()
        );
        assert!(
            matches!(err, FetchError::Challenge { status: 200, .. }),
            "expected Challenge(status=200), got {err:?}"
        );
        assert_eq!(err.exit_code(), 2);

        // 5b. Initial SPA shell replaced across stale-document error immediately invalidates gate check and returns Challenge.
        *mode.lock().unwrap() = "spa_stale_then_interstitial";
        let started = std::time::Instant::now();
        let err = fetch_document(
            &ctx,
            "https://verify.example.com/article",
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("document-replaced interstitial must invalidate gate and return Challenge");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stale-document invalidation must catch interstitial immediately (elapsed={:?})",
            started.elapsed()
        );
        assert!(
            matches!(err, FetchError::Challenge { status: 200, .. }),
            "expected Challenge(status=200), got {err:?}"
        );
        assert_eq!(err.exit_code(), 2);

        // 6. HTTP 202 + x-amzn-waf-action: challenge with empty body returns Challenge (exit 2) immediately before selector polling.
        *mode.lock().unwrap() = "waf_202";
        query_calls.store(0, Ordering::SeqCst);
        outer_html_calls.store(0, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let err = fetch_document(
            &ctx,
            "https://verify.example.com/article",
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("HTTP 202 + x-amzn-waf-action: challenge must return Challenge immediately");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "header challenge must not wait for selector timeout (elapsed={:?})",
            started.elapsed()
        );
        assert_eq!(query_calls.load(Ordering::SeqCst), 0);
        assert_eq!(outer_html_calls.load(Ordering::SeqCst), 0);
        assert!(
            matches!(
                err,
                FetchError::Challenge {
                    status: 202,
                    block_reason: crate::policy::BlockReason::BotChallenge,
                    ..
                }
            ),
            "expected Challenge(status=202, BotChallenge), got {err:?}"
        );
        assert_eq!(err.exit_code(), 2);

        // 7. HTTP 429 + Retry-After: 60 with --wait-for-selector '#article' fails fast with RateLimited (not timeout).
        *mode.lock().unwrap() = "rate_limit_429";
        query_calls.store(0, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let err = fetch_document(
            &ctx,
            "https://verify.example.com/article",
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("HTTP 429 during selector wait must fail fast with RateLimited");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "HTTP 429 must not burn selector timeout (elapsed={:?})",
            started.elapsed()
        );
        assert_eq!(query_calls.load(Ordering::SeqCst), 1);
        match err {
            FetchError::Blocked {
                status: 429,
                reason: crate::policy::BlockReason::RateLimited,
                ref detail,
                ..
            } => {
                assert!(
                    detail.contains("Retry-After: 60s") && detail.contains("retry-after=60"),
                    "expected Retry-After interval in detail, got: {detail}"
                );
            }
            other => panic!("expected Blocked(429, RateLimited), got {other:?}"),
        }

        // 8. HTTP 404 with --wait-for-selector '#article' fails fast with HttpError(404) (not timeout).
        *mode.lock().unwrap() = "not_found_404";
        query_calls.store(0, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let err = fetch_document(
            &ctx,
            "https://verify.example.com/article",
            &FetchOptions {
                render: RenderMode::Cdp,
                wait_for_selector: Some("#article".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("HTTP 404 during selector wait must fail fast with HttpError");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "HTTP 404 must not burn selector timeout (elapsed={:?})",
            started.elapsed()
        );
        assert_eq!(query_calls.load(Ordering::SeqCst), 1);
        assert!(
            matches!(err, FetchError::HttpError { status: 404, .. }),
            "expected HttpError(404), got {err:?}"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn authenticated_cdp_fails_fast_on_definitive_challenge_headers_before_load_event() {
        use super::super::{CdpAuthSeed, CdpRenderOptions, CdpRenderer};
        use crate::auth::storage_state::{
            CanonicalOrigin, CdpCookieSeed, CookieDomainPin, SameSite,
        };
        use crate::auth::SecretString;
        use crate::policy::BlockReason;
        use crate::transport::ChallengeTransportError;

        let scenario = Arc::new(Mutex::new("cf_403"));
        let removed_scripts = Arc::new(Mutex::new(Vec::<String>::new()));
        let runtime_eval_calls = Arc::new(AtomicU64::new(0));
        let scenario_bg = Arc::clone(&scenario);
        let removed_bg = Arc::clone(&removed_scripts);
        let runtime_eval_bg = Arc::clone(&runtime_eval_calls);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let scenario = Arc::clone(&scenario_bg);
                let removed_scripts = Arc::clone(&removed_bg);
                let runtime_eval_calls = Arc::clone(&runtime_eval_bg);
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
                                let current = *scenario.lock().unwrap();
                                let messages = match method {
                                    "Target.createBrowserContext" => {
                                        vec![reply(json!({ "browserContextId": "ctx-auth" }))]
                                    }
                                    "Target.createTarget" => {
                                        vec![reply(json!({ "targetId": "t-auth" }))]
                                    }
                                    "Target.getTargetInfo" => vec![reply(json!({
                                        "targetInfo": {
                                            "targetId": "t-auth",
                                            "browserContextId": "ctx-auth"
                                        }
                                    }))],
                                    "Target.attachToTarget" => {
                                        vec![reply(json!({ "sessionId": "s-auth" }))]
                                    }
                                    "Page.getFrameTree" => vec![reply(
                                        json!({ "frameTree": { "frame": { "id": "mf-auth" } } }),
                                    )],
                                    "Page.addScriptToEvaluateOnNewDocument" => {
                                        vec![reply(json!({ "identifier": "ls-script-1" }))]
                                    }
                                    "Page.removeScriptToEvaluateOnNewDocument" => {
                                        if let Some(ident) = val["params"]["identifier"].as_str() {
                                            removed_scripts.lock().unwrap().push(ident.to_string());
                                        }
                                        if current == "aws_202_hang_remove" {
                                            // Simulate unresponsive browser on script removal RPC.
                                            vec![]
                                        } else {
                                            vec![reply(json!({}))]
                                        }
                                    }
                                    "Page.enable"
                                    | "Network.enable"
                                    | "Fetch.enable"
                                    | "Target.setAutoAttach"
                                    | "Network.setCookies"
                                    | "Target.closeTarget"
                                    | "Target.disposeBrowserContext" => vec![reply(json!({}))],
                                    "Runtime.evaluate" => {
                                        runtime_eval_calls.fetch_add(1, Ordering::SeqCst);
                                        vec![reply(json!({ "result": { "value": false } }))]
                                    }
                                    "Page.navigate" => {
                                        let (status, headers) = match current {
                                            "aws_202"
                                            | "aws_202_hang_remove"
                                            | "aws_202_with_load_event" => (
                                                202,
                                                json!({
                                                    "Content-Type": "text/html",
                                                    "x-amzn-waf-action": "challenge"
                                                }),
                                            ),
                                            _ => (
                                                403,
                                                json!({
                                                    "Content-Type": "text/html",
                                                    "cf-mitigated": "challenge"
                                                }),
                                            ),
                                        };
                                        let mut out = vec![event(
                                            "Network.responseReceived",
                                            json!({
                                                "requestId": "req-auth",
                                                "frameId": "mf-auth",
                                                "type": "Document",
                                                "response": {
                                                    "url": "https://portal.example.com/private",
                                                    "status": status,
                                                    "mimeType": "text/html",
                                                    "headers": headers
                                                }
                                            }),
                                        )];
                                        if current == "aws_202_with_load_event" {
                                            // Both challenge headers and loadEventFired arrive
                                            // before Page.navigate completes: header challenge
                                            // must still win without running verify_local_storage_seeded.
                                            out.push(event("Page.loadEventFired", json!({})));
                                        }
                                        out.push(reply(
                                            json!({ "frameId": "mf-auth", "loaderId": "req-auth" }),
                                        ));
                                        out
                                    }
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

        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-cdp-auth-chl-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();
        let renderer = CdpRenderer::new(
            format!("ws://{addr}/devtools/browser"),
            state_dir.clone(),
            None,
        );
        let target_url = url::Url::parse("https://portal.example.com/private").unwrap();
        let origin = CanonicalOrigin::from_url(&target_url).unwrap();
        let pin = CookieDomainPin::parse("portal.example.com").unwrap();
        let make_cookie = || CdpCookieSeed {
            name: "sid".to_string(),
            value: SecretString::new("tok"),
            domain: "portal.example.com".to_string(),
            host_only: true,
            path: "/".to_string(),
            secure: true,
            http_only: true,
            same_site: SameSite::Lax,
            expires: None,
        };

        // 1. Cookie-only authenticated CDP receiving HTTP 403 + cf-mitigated: challenge with no loadEventFired.
        let t0 = std::time::Instant::now();
        let err = renderer
            .render(
                target_url.as_str(),
                &CdpRenderOptions {
                    auth_seed: Some(Arc::new(CdpAuthSeed {
                        authorized_origin: origin.clone(),
                        pin: pin.clone(),
                        cookies: vec![make_cookie()],
                        local_storage: Vec::new(),
                    })),
                    ..Default::default()
                },
                Duration::from_secs(10),
            )
            .await
            .expect_err("authenticated CDP must fail fast on cf-mitigated challenge");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "must not burn deadline waiting for loadEventFired (elapsed={:?})",
            t0.elapsed()
        );
        let challenge = err
            .downcast_ref::<ChallengeTransportError>()
            .expect("expected ChallengeTransportError");
        assert_eq!(challenge.status, 403);
        assert_eq!(challenge.block_reason, BlockReason::CloudflareChallenge);

        // 2. LocalStorage-seeded authenticated CDP receiving HTTP 202 + x-amzn-waf-action: challenge
        //    removes the bootstrap script best-effort and fails fast without loadEventFired.
        *scenario.lock().unwrap() = "aws_202";
        let t1 = std::time::Instant::now();
        let err2 = renderer
            .render(
                target_url.as_str(),
                &CdpRenderOptions {
                    auth_seed: Some(Arc::new(CdpAuthSeed {
                        authorized_origin: origin.clone(),
                        pin: pin.clone(),
                        cookies: vec![make_cookie()],
                        local_storage: vec![("token".to_string(), SecretString::new("ls-secret"))],
                    })),
                    ..Default::default()
                },
                Duration::from_secs(10),
            )
            .await
            .expect_err("authenticated CDP must fail fast on AWS WAF 202 challenge");
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "must not burn deadline waiting for loadEventFired (elapsed={:?})",
            t1.elapsed()
        );
        let challenge2 = err2
            .downcast_ref::<ChallengeTransportError>()
            .expect("expected ChallengeTransportError");
        assert_eq!(challenge2.status, 202);
        assert_eq!(challenge2.block_reason, BlockReason::BotChallenge);
        assert_eq!(
            removed_scripts.lock().unwrap().as_slice(),
            &["ls-script-1"],
            "bootstrap localStorage script must be removed best-effort before returning challenge"
        );

        // 3. Unresponsive Page.removeScriptToEvaluateOnNewDocument is bounded by TEARDOWN_GRACE.
        *scenario.lock().unwrap() = "aws_202_hang_remove";
        let t2 = std::time::Instant::now();
        let err3 = renderer
            .render(
                target_url.as_str(),
                &CdpRenderOptions {
                    auth_seed: Some(Arc::new(CdpAuthSeed {
                        authorized_origin: origin.clone(),
                        pin: pin.clone(),
                        cookies: vec![make_cookie()],
                        local_storage: vec![("token".to_string(), SecretString::new("ls-secret"))],
                    })),
                    ..Default::default()
                },
                Duration::from_secs(10),
            )
            .await
            .expect_err("stalled script removal must still fail fast with ChallengeTransportError");
        assert!(
            t2.elapsed() < Duration::from_secs(3),
            "stalled script removal must be bounded by TEARDOWN_GRACE (elapsed={:?})",
            t2.elapsed()
        );
        let challenge3 = err3
            .downcast_ref::<ChallengeTransportError>()
            .expect("expected ChallengeTransportError");
        assert_eq!(challenge3.status, 202);
        assert_eq!(challenge3.block_reason, BlockReason::BotChallenge);

        // 4. When both definitive challenge headers and Page.loadEventFired arrive before
        //    Page.navigate completes, challenge fails fast BEFORE verify_local_storage_seeded.
        *scenario.lock().unwrap() = "aws_202_with_load_event";
        removed_scripts.lock().unwrap().clear();
        runtime_eval_calls.store(0, Ordering::SeqCst);
        let err4 = renderer
            .render(
                target_url.as_str(),
                &CdpRenderOptions {
                    auth_seed: Some(Arc::new(CdpAuthSeed {
                        authorized_origin: origin,
                        pin,
                        cookies: vec![make_cookie()],
                        local_storage: vec![("token".to_string(), SecretString::new("ls-secret"))],
                    })),
                    ..Default::default()
                },
                Duration::from_secs(10),
            )
            .await
            .expect_err(
                "challenge headers + loadEventFired before navigate reply must return challenge",
            );
        let challenge4 = err4
            .downcast_ref::<ChallengeTransportError>()
            .expect("expected ChallengeTransportError");
        assert_eq!(challenge4.status, 202);
        assert_eq!(challenge4.block_reason, BlockReason::BotChallenge);
        assert_eq!(
            removed_scripts.lock().unwrap().as_slice(),
            &["ls-script-1"],
            "bootstrap localStorage script must be removed best-effort before returning challenge"
        );
        assert_eq!(
            runtime_eval_calls.load(Ordering::SeqCst),
            0,
            "verify_local_storage_seeded must not run after definitive challenge headers"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn contains_custom_element_tag_detects_hyphenated_tags_and_ignores_standard_html() {
        assert!(super::contains_custom_element_tag(
            "<html><body><borealis-json-gtr></borealis-json-gtr></body></html>"
        ));
        assert!(super::contains_custom_element_tag("<auro-skeleton/>"));
        assert!(!super::contains_custom_element_tag(
            "<html><body><div data-foo-bar=\"1-2\"><p>51-70 lbs</p></div></body></html>"
        ));
    }

    #[tokio::test]
    async fn cdp_read_outer_html_upgrades_custom_elements_with_open_shadow_dom() {
        use super::super::{CdpRenderOptions, CdpRenderer};
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let eval_calls = Arc::new(AtomicUsize::new(0));
        let eval_calls_srv = Arc::clone(&eval_calls);
        let page_kind = Arc::new(Mutex::new("shadow"));
        let page_kind_srv = Arc::clone(&page_kind);

        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let eval_calls = Arc::clone(&eval_calls_srv);
                let page_kind = Arc::clone(&page_kind_srv);
                tokio::spawn(async move {
                    let Ok(mut ws) = accept_server_with_headers(stream, |_, _| Ok(())).await else {
                        return;
                    };
                    while let Ok(Some(msg)) = ws.recv().await {
                        match msg {
                            WsMessage::Text(raw) => {
                                let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
                                let id = val["id"].as_i64().unwrap();
                                let method = val["method"].as_str().unwrap_or("");
                                let sid = val["sessionId"].as_str().map(str::to_string);
                                let reply = |result: serde_json::Value| {
                                    let mut obj = json!({ "id": id, "result": result });
                                    if let Some(ref s) = sid {
                                        obj["sessionId"] = json!(s);
                                    }
                                    WsMessage::Text(obj.to_string())
                                };
                                let event = |m: &str, params: serde_json::Value| {
                                    let mut obj = json!({ "method": m, "params": params });
                                    if let Some(ref s) = sid {
                                        obj["sessionId"] = json!(s);
                                    }
                                    WsMessage::Text(obj.to_string())
                                };
                                let current = *page_kind.lock().unwrap();
                                let msgs = match method {
                                    "Target.createTarget" => {
                                        vec![reply(json!({ "targetId": "t-sd" }))]
                                    }
                                    "Target.attachToTarget" => {
                                        vec![reply(json!({ "sessionId": "s-sd" }))]
                                    }
                                    "Target.closeTarget" | "Page.enable" | "Network.enable"
                                    | "Fetch.enable" => vec![reply(json!({}))],
                                    "Page.getFrameTree" => vec![reply(
                                        json!({ "frameTree": { "frame": { "id": "mf" } } }),
                                    )],
                                    "Page.navigate" => vec![
                                        event(
                                            "Network.responseReceived",
                                            json!({
                                                "requestId": "req-sd",
                                                "frameId": "mf",
                                                "type": "Document",
                                                "response": {
                                                    "url": "https://airline.example.com/bags",
                                                    "status": 200,
                                                    "mimeType": "text/html",
                                                    "headers": { "Content-Type": "text/html; charset=utf-8" }
                                                }
                                            }),
                                        ),
                                        reply(json!({ "frameId": "mf", "loaderId": "req-sd" })),
                                        event("Page.loadEventFired", json!({})),
                                    ],
                                    "Kitesurf.getPageState" => vec![reply(json!({ "seq": 1 }))],
                                    "DOM.getDocument" => {
                                        vec![reply(json!({ "root": { "nodeId": 1 } }))]
                                    }
                                    "DOM.getOuterHTML" => {
                                        let html = if current == "shadow" {
                                            "<html><head><title>Bags</title></head><body><fee-table></fee-table></body></html>"
                                        } else {
                                            "<html><head><title>Plain</title></head><body><main><p>Standard light DOM paragraph.</p></main></body></html>"
                                        };
                                        vec![reply(json!({ "outerHTML": html }))]
                                    }
                                    "Runtime.evaluate" => {
                                        eval_calls.fetch_add(1, Ordering::SeqCst);
                                        let flattened = "<html><head><title>Bags</title></head><body><fee-table><template shadowrootmode=\"open\"><p>First checked bag is $45 USD.</p></template></fee-table></body></html>";
                                        vec![reply(json!({ "result": { "value": flattened } }))]
                                    }
                                    _ => vec![reply(json!({}))],
                                };
                                for m in msgs {
                                    if ws.send(m).await.is_err() {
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

        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-cdp-shadow-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();
        let renderer = CdpRenderer::new(
            format!("ws://{addr}/devtools/browser"),
            state_dir.clone(),
            None,
        );

        // 1. Custom-element page upgrades via Runtime.evaluate and returns flattened shadow HTML.
        let shadow_res = renderer
            .render(
                "https://airline.example.com/bags",
                &CdpRenderOptions::default(),
                Duration::from_secs(10),
            )
            .await
            .expect("shadow CDP render should succeed");
        assert!(shadow_res.html.contains("shadowrootmode=\"open\""));
        assert!(shadow_res.html.contains("First checked bag is $45 USD."));
        assert_eq!(eval_calls.load(Ordering::SeqCst), 1);

        // 2. Inverse: standard light-DOM page skips Runtime.evaluate completely.
        *page_kind.lock().unwrap() = "plain";
        eval_calls.store(0, Ordering::SeqCst);
        let plain_res = renderer
            .render(
                "https://airline.example.com/bags",
                &CdpRenderOptions::default(),
                Duration::from_secs(10),
            )
            .await
            .expect("plain CDP render should succeed");
        assert!(plain_res.html.contains("Standard light DOM paragraph."));
        assert_eq!(eval_calls.load(Ordering::SeqCst), 0);

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
