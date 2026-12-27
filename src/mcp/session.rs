//! Each session owns one frame reader, one single-task concurrent dispatcher,
//! and one writer.
//!
//! Up to `MAX_CONCURRENT_MCP_CALLS` tool calls run concurrently inside the
//! dispatcher task via cooperative polling (`poll_next_active`), with no extra
//! detached tasks so dropping an active call immediately cancels its transport
//! and child-process guards.
//!
//! Admission & visibility contract:
//! - `ping` is answered immediately without entering the queue.
//! - `initialize` is strictly serialized: it waits for all active calls to
//!   drain before executing, and later calls wait behind it.
//! - Duplicate active or queued JSON-RPC IDs (exact type: numeric `2` != string
//!   `"2"`) are rejected with `-32600` without disturbing the existing call.
//! - `pleb_evidence(capture)` holds no session barrier or collection lock
//!   during network fetch/projection; concurrent reads/lists/captures overlap
//!   freely, and calls issued after `capture` replies observe the committed
//!   snapshot via the store's `flock`.
//! - `pleb_evidence(delete)` sets a brief per-collection admission barrier
//!   while its blocking commit executes, ensuring subsequent same-collection
//!   calls observe the deleted state without blocking unrelated collections.
//! - Mutating `capture` and `delete` calls carry an atomic [`CommitBoundary`]
//!   (`Cancellable -> Committed`). Once entered, `notifications/cancelled` can
//!   no longer drop the future or suppress its actual outcome.
//! - A stdio session switches to a replaced `pleb` binary between requests (see `upgrade`).
//! - Closing stdin (EOF) drains all accepted active and queued requests.

use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, BufRead};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::task::Poll;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite};
use tokio::sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore};

use super::upgrade::{self, Progress, Upgrader};
use super::{
    call_tool, emits_structured_content, plan_request, protocol_request, write_json_error,
    write_json_line, write_json_result, EvidenceActionKind, RpcError, ToolCall, WireBudget,
    MAX_MCP_LINE_BYTES,
};
use crate::context::RuntimeContext;

const MAX_MCP_ID_BYTES: usize = 1024;
const MAX_CONCURRENT_MCP_CALLS: usize = 4;
const MAX_PENDING: usize = 32;
const MAX_PENDING_BYTES: usize = 2 * MAX_MCP_LINE_BYTES;

/// Requests and cancellation notifications use precisely the same ID domain.
/// No coercion between strings, signed integers and nonnegative integers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CanonicalRequestId {
    String(String),
    Unsigned(u64),
    Signed(i64),
}

impl CanonicalRequestId {
    fn from_value(value: &Value) -> Option<Self> {
        if let Some(s) = value.as_str() {
            return (s.len() <= MAX_MCP_ID_BYTES && value.to_string().len() <= MAX_MCP_ID_BYTES)
                .then(|| Self::String(s.to_owned()));
        }
        value
            .as_u64()
            .map(Self::Unsigned)
            .or_else(|| value.as_i64().map(Self::Signed))
    }
}

const COMMIT_STATE_CANCELLABLE: u8 = 0;
const COMMIT_STATE_COMMITTED: u8 = 1;
const COMMIT_STATE_CANCELLED: u8 = 2;

/// Atomic one-way `Cancellable -> Committed | Cancelled` marker shared between
/// the dispatcher and mutating evidence calls (`capture` and `delete`).
#[derive(Clone, Default)]
pub(super) struct CommitBoundary(Arc<AtomicU8>);

impl CommitBoundary {
    pub(super) fn new() -> Self {
        Self(Arc::new(AtomicU8::new(COMMIT_STATE_CANCELLABLE)))
    }

    pub(super) fn try_mark_committed(&self) -> bool {
        match self.0.compare_exchange(
            COMMIT_STATE_CANCELLABLE,
            COMMIT_STATE_COMMITTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(COMMIT_STATE_COMMITTED) => true,
            Err(_) => false,
        }
    }

    #[cfg(test)]
    pub(super) fn mark_committed(&self) {
        let _ = self.try_mark_committed();
    }

    pub(super) fn try_mark_cancelled(&self) -> bool {
        self.0
            .compare_exchange(
                COMMIT_STATE_CANCELLABLE,
                COMMIT_STATE_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

/// Shared cancellation flag flipped when an `ActiveCall` is dropped before
/// entering its commit boundary.
#[derive(Clone, Default)]
pub(super) struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub(super) fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub(super) fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(super) fn is_canceled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Concurrency slot permit shared with detached `spawn_blocking` extraction
/// work so canceling a request cannot release the slot until blocking work exits.
pub(super) struct SlotPermit {
    permit: Option<OwnedSemaphorePermit>,
    notify: Arc<Notify>,
}

impl SlotPermit {
    fn new(permit: OwnedSemaphorePermit, notify: Arc<Notify>) -> Self {
        Self {
            permit: Some(permit),
            notify,
        }
    }

    #[cfg(test)]
    pub(super) async fn for_test() -> Arc<Self> {
        let sem = Arc::new(Semaphore::new(1));
        let permit = sem.acquire_owned().await.expect("test permit");
        Arc::new(Self::new(permit, Arc::new(Notify::new())))
    }
}

impl Drop for SlotPermit {
    fn drop(&mut self) {
        // Release the semaphore permit BEFORE notifying the dispatcher so it
        // never wakes, observes zero available permits, and deadlocks.
        drop(self.permit.take());
        self.notify.notify_one();
    }
}

struct CancelOnDrop(CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Default)]
struct Frame {
    bytes: Vec<u8>,
    oversized: bool,
}

impl Frame {
    fn is_empty(&self) -> bool {
        self.bytes.is_empty() && !self.oversized
    }

    // Consume at most one frame. An empty chunk finishes an unterminated
    // final line. Discard oversized bytes through LF, then resume normally.
    fn feed(&mut self, chunk: &[u8]) -> (usize, Option<Incoming>) {
        let end = chunk.iter().position(|&b| b == b'\n');
        let len = end.unwrap_or(chunk.len());
        if !self.oversized && self.bytes.len() + len <= MAX_MCP_LINE_BYTES {
            self.bytes.extend_from_slice(&chunk[..len]);
        } else {
            self.oversized = true;
        }
        if end.is_none() && !chunk.is_empty() {
            return (len, None);
        }
        let frame = std::mem::take(self);
        let message = if frame.oversized {
            Some(Incoming::immediate_unchecked(error(
                Value::Null,
                -32600,
                format!("invalid request: message exceeded {MAX_MCP_LINE_BYTES} byte limit"),
            )))
        } else if let Ok(line) = std::str::from_utf8(&frame.bytes) {
            decode(line)
        } else {
            Some(Incoming::immediate_unchecked(error(
                Value::Null,
                -32700,
                "parse error: input line is not valid UTF-8",
            )))
        };
        (len + usize::from(end.is_some()), message)
    }
}

struct Request {
    id: Value,
    canon_id: CanonicalRequestId,
    method: String,
    params: Option<Value>,
    bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvidenceScope<'a> {
    All,
    One(&'a str),
    Two(&'a str, &'a str),
}

impl<'a> EvidenceScope<'a> {
    fn pair(a: &'a str, b: &'a str) -> Self {
        if a == b {
            Self::One(a)
        } else {
            Self::Two(a, b)
        }
    }

    fn overlaps(self, other: Self) -> bool {
        match (self, other) {
            (Self::All, _) | (_, Self::All) => true,
            (Self::One(a), Self::One(b)) => a == b,
            (Self::One(a), Self::Two(b, c)) | (Self::Two(b, c), Self::One(a)) => a == b || a == c,
            (Self::Two(a, b), Self::Two(c, d)) => a == c || a == d || b == c || b == d,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnedEvidenceScope {
    All,
    One(String),
    Two(String, String),
}

impl OwnedEvidenceScope {
    fn from_iter(mut iter: impl Iterator<Item = String>) -> Self {
        let Some(first) = iter.next() else {
            return Self::All;
        };
        for next in iter {
            if next != first {
                return Self::Two(first, next);
            }
        }
        Self::One(first)
    }

    fn as_borrowed(&self) -> EvidenceScope<'_> {
        match self {
            Self::All => EvidenceScope::All,
            Self::One(a) => EvidenceScope::One(a.as_str()),
            Self::Two(a, b) => EvidenceScope::Two(a.as_str(), b.as_str()),
        }
    }
}

fn parse_citation_collection(raw: &str) -> Option<&str> {
    raw.strip_prefix("cite:")
        .and_then(|rest| rest.split('/').next())
        .filter(|col| !col.is_empty())
}

fn parse_diff_operand_collection(raw: &str) -> Option<&str> {
    if raw.starts_with("cite:") {
        parse_citation_collection(raw)
    } else {
        raw.split_once('/')
            .map(|(col, _)| col)
            .filter(|col| !col.is_empty())
    }
}

impl Request {
    /// Returns the collection scope referenced by a `pleb_evidence` request, if any.
    /// `None` for non-evidence calls; `Some(EvidenceScope::All)` for wildcard calls
    /// (e.g. unfiltered `list`) or calls whose target cannot be resolved before planning.
    fn evidence_admission_scope(&self) -> Option<EvidenceScope<'_>> {
        if self.method != "tools/call" {
            return None;
        }
        let params = self.params.as_ref()?.as_object()?;
        if params.get("name").and_then(Value::as_str) != Some("pleb_evidence") {
            return None;
        }
        let Some(args) = params.get("arguments").and_then(Value::as_object) else {
            return Some(EvidenceScope::All);
        };
        if let Some(col) = args.get("collection").and_then(Value::as_str) {
            return Some(EvidenceScope::One(col));
        }
        if let Some(raw) = args.get("citation").and_then(Value::as_str) {
            return Some(
                parse_citation_collection(raw).map_or(EvidenceScope::All, EvidenceScope::One),
            );
        }
        let left_present = args.get("left").is_some_and(|v| !v.is_null());
        let right_present = args.get("right").is_some_and(|v| !v.is_null());
        if left_present || right_present {
            let left = args
                .get("left")
                .and_then(Value::as_str)
                .and_then(parse_diff_operand_collection);
            let right = args
                .get("right")
                .and_then(Value::as_str)
                .and_then(parse_diff_operand_collection);
            return Some(match (left_present, right_present, left, right) {
                (true, true, Some(a), Some(b)) => EvidenceScope::pair(a, b),
                (true, false, Some(a), _) => EvidenceScope::One(a),
                (false, true, _, Some(b)) => EvidenceScope::One(b),
                _ => EvidenceScope::All,
            });
        }
        Some(EvidenceScope::All)
    }
}

type Reply = (Value, std::result::Result<Value, RpcError>);

enum Incoming {
    Work(Request),
    Cancel(CanonicalRequestId),
    Immediate {
        canon_id: Option<CanonicalRequestId>,
        reply: Reply,
    },
}

impl Incoming {
    fn immediate_unchecked(reply: Reply) -> Self {
        Self::Immediate {
            canon_id: None,
            reply,
        }
    }

    fn immediate_with_id(reply: Reply) -> Self {
        let canon_id = CanonicalRequestId::from_value(&reply.0);
        Self::Immediate { canon_id, reply }
    }
}

fn error(id: Value, code: i64, message: impl Into<String>) -> Reply {
    (
        id,
        Err(RpcError {
            code,
            message: message.into(),
        }),
    )
}

fn decode(line: &str) -> Option<Incoming> {
    let invalid = |code, message| {
        Some(Incoming::immediate_unchecked(error(
            Value::Null,
            code,
            message,
        )))
    };
    if line.trim().is_empty() {
        return None;
    }
    let mut obj = match serde_json::from_str(line.trim()) {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return invalid(-32600, "invalid request: expected JSON object".into()),
        Err(err) => return invalid(-32700, format!("parse error: {err}")),
    };
    let id = obj.remove("id");
    let method = obj.remove("method");
    let valid_version = obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
    if id.is_none() && method.as_ref().is_some_and(Value::is_string) {
        // Notifications never produce a response. Invalid cancellation
        // envelopes must not affect an in-flight call.
        if !valid_version || method?.as_str()? != "notifications/cancelled" {
            return None;
        }
        let params = obj.get("params")?.as_object()?;
        if params
            .get("reason")
            .is_some_and(|reason| !reason.is_string())
        {
            return None;
        }
        return CanonicalRequestId::from_value(params.get("requestId")?).map(Incoming::Cancel);
    }
    let Some(id) = id else {
        return invalid(-32600, "invalid request: missing method".into());
    };
    let Some(canon_id) = CanonicalRequestId::from_value(&id) else {
        return invalid(-32600, format!("invalid request: 'id' must be a string or integer within {MAX_MCP_ID_BYTES} encoded bytes"));
    };
    if !valid_version {
        return Some(Incoming::immediate_with_id(error(
            id,
            -32600,
            "invalid request: expected jsonrpc 2.0",
        )));
    }
    let Some(Value::String(method)) = method else {
        return Some(Incoming::immediate_with_id(error(
            id,
            -32600,
            "invalid request: missing string method",
        )));
    };
    if method.starts_with("notifications/") {
        return Some(Incoming::immediate_with_id(error(
            id,
            -32600,
            "invalid request: notifications must omit id",
        )));
    }
    if method == "ping" {
        return Some(Incoming::immediate_with_id((id, Ok(json!({})))));
    }
    Some(Incoming::Work(Request {
        id,
        canon_id,
        method,
        params: obj.remove("params"),
        bytes: line.len(),
    }))
}

type Input = io::Result<Incoming>;

async fn read_frames(mut reader: impl AsyncBufRead + Unpin, tx: mpsc::Sender<Input>) -> Result<()> {
    let mut frame = Frame::default();
    loop {
        let (len, message) = frame.feed(reader.fill_buf().await?);
        reader.consume(len);
        if let Some(message) = message {
            tx.send(Ok(message)).await?;
        }
        if len == 0 {
            return Ok(());
        }
    }
}

/// Sends replies to the writer and counts them, so the reader can tell when all are flushed.
struct ReplySink {
    tx: mpsc::Sender<Reply>,
    progress: Arc<Progress>,
}

impl ReplySink {
    async fn send(&self, reply: Reply) -> std::result::Result<(), mpsc::error::SendError<Reply>> {
        self.progress.reply_queued();
        self.tx.send(reply).await
    }
}

async fn write_replies(
    mut writer: impl AsyncWrite + Unpin,
    mut rx: mpsc::Receiver<Reply>,
    progress: Arc<Progress>,
) -> Result<()> {
    while let Some((id, result)) = rx.recv().await {
        match result {
            Ok(result) => write_json_result(&mut writer, id, result).await?,
            Err(err) => write_json_error(&mut writer, id, err.code, err.message).await?,
        }
        progress.reply_written();
    }
    Ok(())
}

type CallFuture = Pin<Box<dyn Future<Output = std::result::Result<Value, RpcError>> + Send>>;

struct ActiveCall {
    id: Value,
    canon_id: CanonicalRequestId,
    commit_boundary: CommitBoundary,
    cancel_token: CancelToken,
    /// Collection scope targeted by an active `pleb_evidence(delete)` (blocks later overlapping calls).
    delete_barrier: Option<OwnedEvidenceScope>,
    /// Collection scope(s) held by an active non-`capture` evidence call so a later `delete`
    /// never overtakes an already-running `read`/`outline`/`search`/`diff`/`list` on the same
    /// collection. `Capture` keeps this `None` so network fetches never block same-collection
    /// reads or deletes. `OwnedEvidenceScope::All` denotes a wildcard scope (e.g. unfiltered `list`).
    evidence_read_scopes: Option<OwnedEvidenceScope>,
    fut: CallFuture,
}

async fn poll_next_active(active: &mut Vec<ActiveCall>) -> Reply {
    std::future::poll_fn(|cx| {
        for idx in 0..active.len() {
            if let Poll::Ready(result) = active[idx].fut.as_mut().poll(cx) {
                let done = active.swap_remove(idx);
                return Poll::Ready((done.id, result));
            }
        }
        Poll::Pending
    })
    .await
}

fn request_is_evidence_delete(request: &Request) -> bool {
    if request.method != "tools/call" {
        return false;
    }
    request
        .params
        .as_ref()
        .and_then(Value::as_object)
        .filter(|p| p.get("name").and_then(Value::as_str) == Some("pleb_evidence"))
        .and_then(|p| p.get("arguments"))
        .and_then(Value::as_object)
        .and_then(|a| a.get("action"))
        .and_then(Value::as_str)
        == Some("delete")
}

fn blocked_by_collection_barrier(
    request: &Request,
    pending_prefix: &[Request],
    active: &[ActiveCall],
) -> bool {
    let Some(scope) = request.evidence_admission_scope() else {
        return false;
    };
    let is_delete = request_is_evidence_delete(request);
    // Any evidence call on collection C waits behind an active or earlier queued `Delete`
    // whose scope overlaps C so a later read/list/write never skips ahead of a pending deletion.
    if active.iter().any(|call| {
        call.delete_barrier
            .as_ref()
            .is_some_and(|deleting| deleting.as_borrowed().overlaps(scope))
    }) || pending_prefix.iter().any(|earlier| {
        request_is_evidence_delete(earlier)
            && earlier
                .evidence_admission_scope()
                .is_some_and(|deleting| deleting.overlaps(scope))
    }) {
        return true;
    }
    // A `Delete` on collection C also waits behind any active non-`Capture`
    // evidence call (and any earlier queued `pleb_evidence` call) whose scope overlaps C
    // so `delete` never overtakes an already-submitted `read`/`outline`/`search`/`list`/`diff`.
    if is_delete {
        if active.iter().any(|call| {
            call.evidence_read_scopes
                .as_ref()
                .is_some_and(|scopes| scopes.as_borrowed().overlaps(scope))
        }) {
            return true;
        }
        if pending_prefix.iter().any(|earlier| {
            earlier
                .evidence_admission_scope()
                .is_some_and(|earlier| earlier.overlaps(scope))
        }) {
            return true;
        }
    }
    false
}

fn cancel_active_or_pending(
    target: &CanonicalRequestId,
    active: &mut Vec<ActiveCall>,
    pending: &mut VecDeque<Request>,
) {
    if let Some(pos) = active.iter().position(|call| &call.canon_id == target) {
        if active[pos].commit_boundary.try_mark_cancelled() {
            active[pos].cancel_token.cancel();
            // Drop removes the future immediately, cancelling sockets and child workers.
            drop(active.swap_remove(pos));
        }
        return;
    }
    pending.retain(|req| req.method != "tools/call" || &req.canon_id != target);
}

fn build_active_call(
    ctx: &Arc<RuntimeContext>,
    protocol: Option<&'static str>,
    id: Value,
    canon_id: CanonicalRequestId,
    plan: ToolCall,
    slot_permit: Arc<SlotPermit>,
) -> ActiveCall {
    let diff_ref_collection = |r: &crate::evidence::diff::DiffReference| match r {
        crate::evidence::diff::DiffReference::Citation(h) => h.collection.as_str().to_owned(),
        crate::evidence::diff::DiffReference::Snapshot { collection, .. } => {
            collection.as_str().to_owned()
        }
    };
    let (delete_barrier, evidence_read_scopes) = match &plan {
        ToolCall::Evidence(args) if args.action == EvidenceActionKind::Delete => (
            Some(
                args.collection
                    .as_ref()
                    .map_or(OwnedEvidenceScope::All, |col| {
                        OwnedEvidenceScope::One(col.as_str().to_owned())
                    }),
            ),
            None,
        ),
        ToolCall::Evidence(args) if args.action == EvidenceActionKind::Capture => (None, None),
        ToolCall::Evidence(args) => {
            let mut scopes = Vec::new();
            if let Some(col) = &args.collection {
                scopes.push(col.as_str().to_owned());
            }
            if let Some(citation) = &args.citation {
                scopes.push(citation.collection.as_str().to_owned());
            }
            if let Some(left) = &args.left {
                scopes.push(diff_ref_collection(left));
            }
            if let Some(right) = &args.right {
                scopes.push(diff_ref_collection(right));
            }
            (
                None,
                Some(OwnedEvidenceScope::from_iter(scopes.into_iter())),
            )
        }
        _ => (None, None),
    };
    let commit_boundary = CommitBoundary::new();
    let commit_for_call = commit_boundary.clone();
    let cancel_token = CancelToken::new();
    let cancel_for_call = cancel_token.clone();
    let ctx_call = Arc::clone(ctx);
    let id_for_budget = id.clone();
    let structured = emits_structured_content(protocol);
    let fut: CallFuture = Box::pin(async move {
        let _cancel_on_drop = CancelOnDrop(cancel_for_call.clone());
        let budget = WireBudget {
            id: &id_for_budget,
            structured,
        };
        let cancelled = Arc::clone(&cancel_for_call.0);
        let lease = (Arc::clone(&slot_permit), ctx_call.track_background_work());
        // Keep the large acquisition future out of the dispatcher and
        // task-local wrappers. Four live calls must fit on a worker stack.
        let call_fut = Box::pin(call_tool(
            &ctx_call,
            budget,
            plan,
            commit_for_call,
            cancel_for_call,
            slot_permit,
        ));
        crate::work::scope(cancelled, lease, call_fut).await
    });
    ActiveCall {
        id,
        canon_id,
        commit_boundary,
        cancel_token,
        delete_barrier,
        evidence_read_scopes,
        fut,
    }
}

/// Returns `Ok(true)` when any pending item (including `initialize` waiting for
/// all `MAX_CONCURRENT_MCP_CALLS` permits, or a `tools/call` waiting for 1 permit)
/// could not be admitted because of held semaphore permits.
async fn admit_runnable(
    ctx: &Arc<RuntimeContext>,
    protocol: &mut Option<&'static str>,
    pending: &mut VecDeque<Request>,
    active: &mut Vec<ActiveCall>,
    replies: &ReplySink,
    slot_sem: &Arc<Semaphore>,
    slot_notify: &Arc<Notify>,
) -> Result<bool> {
    let mut blocked_on_slots = false;
    let mut idx = 0;
    while idx < pending.len() {
        let method = pending[idx].method.as_str();
        if method == "initialize" {
            if idx == 0 && active.is_empty() {
                if slot_sem.available_permits() == MAX_CONCURRENT_MCP_CALLS {
                    let req = pending.pop_front().expect("index 0 exists");
                    let result = protocol_request(ctx, &req.method, req.params.as_ref(), protocol);
                    replies.send((req.id, result)).await?;
                    continue;
                }
                blocked_on_slots = true;
            }
            // Keep `initialize` strictly ordered against both active and queued requests.
            break;
        }
        if method != "tools/call" {
            let req = pending.remove(idx).expect("index exists");
            let result = protocol_request(ctx, &req.method, req.params.as_ref(), protocol);
            replies.send((req.id, result)).await?;
            continue;
        }
        let slot_unavailable = slot_sem.available_permits() == 0;
        let blocked = active.len() >= MAX_CONCURRENT_MCP_CALLS || slot_unavailable || {
            let earlier = pending.make_contiguous();
            blocked_by_collection_barrier(&earlier[idx], &earlier[..idx], active)
        };
        if blocked {
            if slot_unavailable && active.len() < MAX_CONCURRENT_MCP_CALLS {
                blocked_on_slots = true;
            }
            idx += 1;
            continue;
        }
        let Ok(permit) = Arc::clone(slot_sem).try_acquire_owned() else {
            blocked_on_slots = true;
            idx += 1;
            continue;
        };
        let req = pending.remove(idx).expect("index exists");
        match plan_request(ctx, req.params) {
            Ok(plan) => {
                let slot_permit = Arc::new(SlotPermit::new(permit, Arc::clone(slot_notify)));
                active.push(build_active_call(
                    ctx,
                    *protocol,
                    req.id,
                    req.canon_id,
                    plan,
                    slot_permit,
                ));
            }
            Err(err) => {
                drop(permit);
                replies.send((req.id, Err(err))).await?;
            }
        }
    }
    Ok(blocked_on_slots)
}

fn is_duplicate_id(
    canon_id: &CanonicalRequestId,
    active: &[ActiveCall],
    pending: &VecDeque<Request>,
) -> bool {
    active.iter().any(|c| &c.canon_id == canon_id)
        || pending.iter().any(|r| &r.canon_id == canon_id)
}

async fn dispatch(
    ctx: Arc<RuntimeContext>,
    rx: mpsc::Receiver<Input>,
    replies: ReplySink,
    protocol: Option<&'static str>,
) -> Result<()> {
    let slot_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_MCP_CALLS));
    let slot_notify = Arc::new(Notify::new());
    dispatch_with_slots(ctx, rx, replies, protocol, slot_sem, slot_notify).await
}

async fn dispatch_with_slots(
    ctx: Arc<RuntimeContext>,
    mut rx: mpsc::Receiver<Input>,
    replies: ReplySink,
    mut protocol: Option<&'static str>,
    slot_sem: Arc<Semaphore>,
    slot_notify: Arc<Notify>,
) -> Result<()> {
    let mut received = 0;
    let mut pending = VecDeque::<Request>::new();
    let mut active = Vec::<ActiveCall>::new();
    let mut input_closed = false;

    loop {
        // Register and enable the notification BEFORE checking `slot_sem` in
        // `admit_runnable` so no permit release racing admission can lose a wakeup.
        let slot_notified = slot_notify.notified();
        tokio::pin!(slot_notified);
        slot_notified.as_mut().enable();

        let blocked_on_slots = admit_runnable(
            &ctx,
            &mut protocol,
            &mut pending,
            &mut active,
            &replies,
            &slot_sem,
            &slot_notify,
        )
        .await?;

        if active.is_empty() && pending.is_empty() {
            replies.progress.mark_handled(received, protocol);
            if input_closed {
                return Ok(());
            }
        }

        let next = if !active.is_empty() && !input_closed {
            tokio::select! {
                biased;
                reply = poll_next_active(&mut active) => {
                    replies.send(reply).await?;
                    continue;
                }
                _ = &mut slot_notified, if blocked_on_slots => {
                    continue;
                }
                next = rx.recv() => next.transpose()?,
            }
        } else if !active.is_empty() {
            // EOF received: drain every accepted active and queued call.
            tokio::select! {
                biased;
                reply = poll_next_active(&mut active) => {
                    replies.send(reply).await?;
                    continue;
                }
                _ = &mut slot_notified, if blocked_on_slots => {
                    continue;
                }
            }
        } else if blocked_on_slots && !input_closed {
            tokio::select! {
                biased;
                _ = &mut slot_notified => {
                    continue;
                }
                next = rx.recv() => next.transpose()?,
            }
        } else if blocked_on_slots {
            slot_notified.await;
            continue;
        } else if !input_closed {
            rx.recv().await.transpose()?
        } else {
            return Ok(());
        };

        received += usize::from(next.is_some());
        match next {
            None => input_closed = true,
            Some(Incoming::Immediate { canon_id, reply }) => {
                if canon_id
                    .as_ref()
                    .is_some_and(|cid| is_duplicate_id(cid, &active, &pending))
                {
                    replies
                        .send(error(
                            reply.0,
                            -32600,
                            "invalid request: duplicate active request id",
                        ))
                        .await?;
                    continue;
                }
                replies.send(reply).await?;
            }
            Some(Incoming::Cancel(target)) => {
                cancel_active_or_pending(&target, &mut active, &mut pending);
            }
            Some(Incoming::Work(request)) => {
                if is_duplicate_id(&request.canon_id, &active, &pending) {
                    replies
                        .send(error(
                            request.id,
                            -32600,
                            "invalid request: duplicate active request id",
                        ))
                        .await?;
                    continue;
                }
                let pending_bytes: usize = pending.iter().map(|r| r.bytes).sum();
                if pending.len() >= MAX_PENDING || pending_bytes + request.bytes > MAX_PENDING_BYTES
                {
                    replies
                        .send(error(request.id, -32000, "MCP request queue full"))
                        .await?;
                } else {
                    pending.push_back(request);
                }
            }
        }
    }
}

async fn serve_session(
    ctx: Arc<RuntimeContext>,
    requests: mpsc::Receiver<Input>,
    writer: impl AsyncWrite + Unpin,
    progress: Arc<Progress>,
    protocol: Option<&'static str>,
) -> Result<()> {
    let (tx, output) = mpsc::channel(8);
    let replies = ReplySink {
        tx,
        progress: Arc::clone(&progress),
    };
    let result = tokio::try_join!(
        dispatch(Arc::clone(&ctx), requests, replies, protocol),
        write_replies(writer, output, progress)
    );
    if let Some(renderer) = ctx.cdp_renderer() {
        renderer.drain().await;
    }
    result.map(|_| ())
}

pub async fn serve_stdio(ctx: Arc<RuntimeContext>) -> Result<()> {
    // Tokio stdin uses a non-cancellable blocking read. As in batch mode,
    // keep that read outside the runtime so a broken stdout can end the CLI
    // even when the peer keeps stdin open.
    let (tx, rx) = mpsc::channel(1);
    let progress = Arc::new(Progress::default());
    let mut upgrader = Upgrader::new(Arc::clone(&ctx), Arc::clone(&progress));
    let protocol = upgrade::resumed_protocol();
    let mut stdout = tokio::io::stdout();
    if protocol.is_some() {
        // This process just switched binaries. The host still has the old tool schemas.
        write_json_line(
            &mut stdout,
            &json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
        )
        .await?;
    }
    std::thread::Builder::new()
        .name("mcp-stdin".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut frame = Frame::default();
            let mut sent = 0;
            let mut buffered = false;
            while !tx.is_closed() {
                if !buffered && frame.is_empty() {
                    upgrader.before_read(sent);
                }
                let (len, message) = match stdin.fill_buf() {
                    Ok(chunk) => {
                        let (len, message) = frame.feed(chunk);
                        buffered = len < chunk.len();
                        (len, message)
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        let _ = tx.blocking_send(Err(err));
                        break;
                    }
                };
                stdin.consume(len);
                if let Some(message) = message {
                    if tx.blocking_send(Ok(message)).is_err() {
                        break;
                    }
                    sent += 1;
                }
                if len == 0 {
                    break;
                }
            }
        })?;
    serve_session(ctx, rx, stdout, progress, protocol).await
}

pub async fn serve_io<R, W>(ctx: Arc<RuntimeContext>, reader: R, writer: W) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (tx, rx) = mpsc::channel(1);
    tokio::try_join!(
        read_frames(reader, tx),
        serve_session(ctx, rx, writer, Arc::default(), None)
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_request_id_distinguishes_strings_and_integers_and_refuses_floats() {
        let num = CanonicalRequestId::from_value(&json!(2));
        let txt = CanonicalRequestId::from_value(&json!("2"));
        let flt = CanonicalRequestId::from_value(&json!(2.0));
        let neg = CanonicalRequestId::from_value(&json!(-2));
        assert_ne!(num, txt);
        assert!(flt.is_none());
        assert!(num.is_some() && txt.is_some());
        assert_ne!(num, neg);
        assert_eq!(num, CanonicalRequestId::from_value(&json!(2)));
    }

    #[test]
    fn commit_boundary_prevents_cancelling_committed_active_call() {
        let boundary = CommitBoundary::new();
        let dropped = Arc::new(AtomicBool::new(false));
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let flag = DropFlag(Arc::clone(&dropped));
        let id = json!(7);
        let canon = CanonicalRequestId::from_value(&id).unwrap();
        let mut active = vec![ActiveCall {
            id,
            canon_id: canon.clone(),
            commit_boundary: boundary.clone(),
            cancel_token: CancelToken::new(),
            delete_barrier: Some(OwnedEvidenceScope::One("audit".into())),
            evidence_read_scopes: None,
            fut: Box::pin(async move {
                let _flag = flag;
                std::future::pending::<()>().await;
                Ok(json!({}))
            }),
        }];
        let mut pending = VecDeque::new();

        // Once committed, cancel must NOT drop the active call.
        boundary.mark_committed();
        cancel_active_or_pending(&canon, &mut active, &mut pending);
        assert_eq!(active.len(), 1);
        assert!(!dropped.load(Ordering::SeqCst));

        // Contrast: uncommitted active call IS dropped immediately on cancel.
        let uncommitted_id = json!("8");
        let uncommitted_canon = CanonicalRequestId::from_value(&uncommitted_id).unwrap();
        let dropped_u = Arc::new(AtomicBool::new(false));
        let flag_u = DropFlag(Arc::clone(&dropped_u));
        active.push(ActiveCall {
            id: uncommitted_id,
            canon_id: uncommitted_canon.clone(),
            commit_boundary: CommitBoundary::new(),
            cancel_token: CancelToken::new(),
            delete_barrier: None,
            evidence_read_scopes: None,
            fut: Box::pin(async move {
                let _flag = flag_u;
                std::future::pending::<()>().await;
                Ok(json!({}))
            }),
        });
        cancel_active_or_pending(&uncommitted_canon, &mut active, &mut pending);
        assert_eq!(active.len(), 1);
        assert!(dropped_u.load(Ordering::SeqCst));
    }

    #[test]
    fn collection_barrier_orders_delete_around_same_collection_reads_without_blocking_others() {
        let mk_req = |id: u64, args: Value| Request {
            id: json!(id),
            canon_id: CanonicalRequestId::Unsigned(id),
            method: "tools/call".into(),
            params: Some(json!({"name": "pleb_evidence", "arguments": args})),
            bytes: 64,
        };
        let mk_active = |id: u64,
                         delete_barrier: Option<OwnedEvidenceScope>,
                         evidence_read_scopes: Option<OwnedEvidenceScope>| {
            ActiveCall {
                id: json!(id),
                canon_id: CanonicalRequestId::Unsigned(id),
                commit_boundary: CommitBoundary::new(),
                cancel_token: CancelToken::new(),
                delete_barrier,
                evidence_read_scopes,
                fut: Box::pin(async { Ok(json!({})) }),
            }
        };

        let del_audit = mk_req(
            2,
            json!({"action": "delete", "collection": "audit", "snapshot_id": "ev_0123456789abcdef"}),
        );
        let read_audit = mk_req(
            3,
            json!({"action": "read", "citation": "cite:audit/ev_0123456789abcdef#doc"}),
        );
        let read_other = mk_req(
            4,
            json!({"action": "read", "citation": "cite:other/ev_0123456789abcdef#doc"}),
        );
        let diff_cross = mk_req(
            5,
            json!({"action": "delete", "collection": "audit", "snapshot_id": "ev_0123456789abcdef"}),
        );

        // Active read on `audit` blocks subsequent `delete(audit)`, not `read(other)`.
        let active_read = [mk_active(
            1,
            None,
            Some(OwnedEvidenceScope::One("audit".into())),
        )];
        assert!(blocked_by_collection_barrier(&del_audit, &[], &active_read));
        assert!(!blocked_by_collection_barrier(
            &read_other,
            &[],
            &active_read
        ));
        assert!(!blocked_by_collection_barrier(
            &read_audit,
            &[],
            &active_read
        ));

        // Active `delete(audit)` blocks subsequent `read(audit)`, not `read(other)`.
        let active_del = [mk_active(
            1,
            Some(OwnedEvidenceScope::One("audit".into())),
            None,
        )];
        assert!(blocked_by_collection_barrier(&read_audit, &[], &active_del));
        assert!(!blocked_by_collection_barrier(
            &read_other,
            &[],
            &active_del
        ));

        // Active `Capture` (`None`, `None`) blocks neither `read(audit)` nor `delete(audit)`.
        let active_capture = [mk_active(1, None, None)];
        assert!(!blocked_by_collection_barrier(
            &read_audit,
            &[],
            &active_capture
        ));
        assert!(!blocked_by_collection_barrier(
            &del_audit,
            &[],
            &active_capture
        ));

        // Active cross-collection `diff` touching `audit` and `other` blocks `delete(audit)`.
        let active_diff = [mk_active(
            1,
            None,
            Some(OwnedEvidenceScope::Two("audit".into(), "other".into())),
        )];
        assert!(blocked_by_collection_barrier(
            &diff_cross,
            &[],
            &active_diff
        ));
        // Earlier queued `read(audit)` blocks later `delete(audit)`.
        assert!(blocked_by_collection_barrier(
            &del_audit,
            std::slice::from_ref(&read_audit),
            &[]
        ));
        // Earlier queued `delete(audit)` blocks later `read(audit)`, not `read(other)`.
        assert!(blocked_by_collection_barrier(
            &read_audit,
            std::slice::from_ref(&del_audit),
            &[]
        ));
        assert!(!blocked_by_collection_barrier(
            &read_other,
            std::slice::from_ref(&del_audit),
            &[]
        ));
    }

    #[test]
    fn queued_cross_collection_diff_blocks_right_hand_delete_and_releases_on_cancel() {
        let mk_req = |id: u64, args: Value| Request {
            id: json!(id),
            canon_id: CanonicalRequestId::Unsigned(id),
            method: "tools/call".into(),
            params: Some(json!({"name": "pleb_evidence", "arguments": args})),
            bytes: 64,
        };

        let del_a = mk_req(
            10,
            json!({"action": "delete", "collection": "col_a", "snapshot_id": "ev_0123456789abcdef"}),
        );
        let del_b = mk_req(
            11,
            json!({"action": "delete", "collection": "col_b", "snapshot_id": "ev_0123456789abcdef"}),
        );
        let del_c = mk_req(
            12,
            json!({"action": "delete", "collection": "col_c", "snapshot_id": "ev_0123456789abcdef"}),
        );

        // Citation diff: left=col_a, right=col_b
        let diff_cite_ab = mk_req(
            1,
            json!({
                "action": "diff",
                "left": "cite:col_a/ev_0123456789abcdef#u1",
                "right": "cite:col_b/ev_0123456789abcdef#u2",
            }),
        );
        // Reversed operands: left=col_b, right=col_a
        let diff_cite_ba = mk_req(
            2,
            json!({
                "action": "diff",
                "left": "cite:col_b/ev_0123456789abcdef#u2",
                "right": "cite:col_a/ev_0123456789abcdef#u1",
            }),
        );
        // Bare snapshot references: left=col_a/ev_..., right=col_b/ev_...
        let diff_bare_ab = mk_req(
            3,
            json!({
                "action": "diff",
                "left": "col_a/ev_0123456789abcdef",
                "right": "col_b/ev_fedcba9876543210",
            }),
        );
        // Malformed diff where right operand has no collection separator -> conservative wildcard
        let diff_malformed = mk_req(
            4,
            json!({
                "action": "diff",
                "left": "col_a/ev_0123456789abcdef",
                "right": "not_a_ref",
            }),
        );

        for diff in [&diff_cite_ab, &diff_cite_ba, &diff_bare_ab] {
            assert!(
                blocked_by_collection_barrier(&del_a, std::slice::from_ref(diff), &[]),
                "diff must block delete(col_a)"
            );
            assert!(
                blocked_by_collection_barrier(&del_b, std::slice::from_ref(diff), &[]),
                "diff must block delete(col_b)"
            );
            assert!(
                !blocked_by_collection_barrier(&del_c, std::slice::from_ref(diff), &[]),
                "diff(col_a, col_b) must NOT block unrelated delete(col_c)"
            );
        }

        // Verify bare operand scope extraction explicitly.
        assert_eq!(
            diff_bare_ab.evidence_admission_scope(),
            Some(EvidenceScope::Two("col_a", "col_b"))
        );
        assert_eq!(
            diff_malformed.evidence_admission_scope(),
            Some(EvidenceScope::All)
        );
        assert!(blocked_by_collection_barrier(
            &del_c,
            std::slice::from_ref(&diff_malformed),
            &[]
        ));

        // Cancelling queued diff(col_a, col_b) immediately unblocks queued delete(col_b).
        let mut active = Vec::new();
        let mut pending = VecDeque::from([diff_bare_ab, del_b]);
        let slices = pending.make_contiguous();
        assert!(blocked_by_collection_barrier(
            &slices[1],
            &slices[..1],
            &active
        ));
        cancel_active_or_pending(&CanonicalRequestId::Unsigned(3), &mut active, &mut pending);
        let slices = pending.make_contiguous();
        assert_eq!(slices.len(), 1);
        assert!(!blocked_by_collection_barrier(
            &slices[0],
            &slices[..0],
            &active
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn saturated_projection_workers_keep_mcp_control_live_and_bound_a_fifth_call() {
        use crate::work::test_gate::{self, Point};
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::time::timeout;

        let state = crate::test_state::TempStateDir::new();
        let ctx = Arc::new(
            RuntimeContext::new(crate::runtime::RuntimeConfig {
                state_dir: state.path().to_owned(),
                use_daemon: false,
                no_web_bot_auth: true,
                ..Default::default()
            })
            .unwrap(),
        );
        let (gate, mut entered) = test_gate::new(Point::Cpu);
        let (mut tx, rx) = tokio::io::duplex(8192);
        let (writer, replies) = tokio::io::duplex(8192);
        let mut lines = BufReader::new(replies).lines();
        let server =
            tokio::spawn(test_gate::CURRENT.scope(gate, serve_io(ctx, BufReader::new(rx), writer)));
        let extract = |id: usize| {
            format!(
                "{}\n",
                json!({
                    "jsonrpc":"2.0", "id": id, "method":"tools/call",
                    "params":{"name":"pleb_extract", "arguments":{"content_type":"text/html",
                        "content":"<main><p>CPU responsiveness marker</p></main>"}}
                })
            )
        };
        let limit = Duration::from_secs(5);
        let mut workers = Vec::new();
        for id in 1..=MAX_CONCURRENT_MCP_CALLS {
            tx.write_all(extract(id).as_bytes()).await.unwrap();
            workers.push(timeout(limit, entered.recv()).await.unwrap().unwrap());
        }
        for id in 1..=MAX_CONCURRENT_MCP_CALLS {
            let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                "params":{"requestId":id}});
            tx.write_all(format!("{cancel}\n").as_bytes())
                .await
                .unwrap();
        }
        tx.write_all(extract(5).as_bytes()).await.unwrap();
        tx.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":6}\n")
            .await
            .unwrap();
        let ping = timeout(limit, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(&ping).unwrap();
        assert_eq!(reply["id"], 6, "{reply}");
        assert!(reply["result"].is_object());
        assert!(entered.try_recv().is_err());
        workers.pop().unwrap().send(()).unwrap();
        let fifth = timeout(limit, entered.recv()).await.unwrap().unwrap();
        for worker in workers {
            worker.send(()).unwrap();
        }
        fifth.send(()).unwrap();
        let line = timeout(limit, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let result: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(result["id"], 5, "{result}");
        assert!(line.contains("CPU responsiveness marker"), "{result}");
        drop(tx);
        timeout(limit, server).await.unwrap().unwrap().unwrap();
        assert!(lines.next_line().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn four_cancelled_scans_keep_their_slots_until_exit_and_unblock_a_writer() {
        use crate::evidence::{search::ON_SCAN_LOCKED, CollectionName, EvidenceStore, McpAccess};
        use std::time::Duration;
        let state = crate::test_state::TempStateDir::new();
        let dir = state.path().to_owned();
        let ctx = Arc::new(
            RuntimeContext::new(crate::runtime::RuntimeConfig {
                state_dir: dir.clone(),
                use_daemon: false,
                no_web_bot_auth: true,
                ..Default::default()
            })
            .unwrap(),
        );
        let store = EvidenceStore::new(&dir).unwrap();
        let name = CollectionName::parse("scans").unwrap();
        let init = move || store.init_collection(&name, 8 << 20, 64, McpAccess::ReadOnly);
        init().unwrap();
        let (entered, mut rx) = mpsc::unbounded_channel();
        let (release, unblock) = (
            Arc::new(std::sync::Mutex::new(false)),
            Arc::new(std::sync::Condvar::new()),
        );
        let latch = (Arc::clone(&release), Arc::clone(&unblock));
        *ON_SCAN_LOCKED.lock().unwrap() = Some(Arc::new(move |root| {
            if root == dir {
                entered.send(()).unwrap();
                let guard = latch.0.lock().unwrap();
                let _ = latch
                    .1
                    .wait_timeout_while(guard, Duration::from_secs(8), |go| !*go)
                    .unwrap();
            }
        }));
        let slots = Arc::new(Semaphore::new(MAX_CONCURRENT_MCP_CALLS));
        let notify = Arc::new(Notify::new());
        let mut pending = VecDeque::new();
        let mut active = Vec::new();
        let (tx, _replies) = mpsc::channel(10);
        let replies = ReplySink {
            tx,
            progress: Arc::default(),
        };
        let mut protocol = Some("2025-11-25");
        for id in 1..=5 {
            pending.push_back(Request {
                id: json!(id), canon_id:CanonicalRequestId::Unsigned(id), method:"tools/call".into(),
                params:Some(json!({"name":"pleb_evidence","arguments":{"action":"search","collection":"scans","query":"anything"}})),
                bytes:128,
            });
        }
        admit_runnable(
            &ctx,
            &mut protocol,
            &mut pending,
            &mut active,
            &replies,
            &slots,
            &notify,
        )
        .await
        .unwrap();
        assert_eq!(active.len(), 4);
        tokio::select! {
            reply = poll_next_active(&mut active) => panic!("scan exited before barrier: {reply:?}"),
            result = tokio::time::timeout(Duration::from_secs(3),async {
                for _ in 0..4 {rx.recv().await.unwrap();}
            }) => result.expect("four searches reached their shared collection lock"),
        }
        // Remove only the observer, not the read guards it is currently holding.
        *ON_SCAN_LOCKED.lock().unwrap() = None;
        let (started, wait) = tokio::sync::oneshot::channel();
        let writer = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            init()
        });
        wait.await.unwrap();
        for id in 1..=4 {
            cancel_active_or_pending(&CanonicalRequestId::Unsigned(id), &mut active, &mut pending);
        }
        assert!(!writer.is_finished());
        assert!(active.is_empty());
        assert_eq!(slots.available_permits(), 0);
        assert!(admit_runnable(
            &ctx,
            &mut protocol,
            &mut pending,
            &mut active,
            &replies,
            &slots,
            &notify
        )
        .await
        .unwrap());
        assert_eq!(pending.len(), 1);
        *release.lock().unwrap() = true;
        unblock.notify_all();
        tokio::time::timeout(Duration::from_secs(3), writer)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while slots.available_permits() < MAX_CONCURRENT_MCP_CALLS {
                notify.notified().await;
            }
        })
        .await
        .unwrap();
        admit_runnable(
            &ctx,
            &mut protocol,
            &mut pending,
            &mut active,
            &replies,
            &slots,
            &notify,
        )
        .await
        .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, json!(5));
        assert!(poll_next_active(&mut active).await.1.is_ok());
    }

    #[tokio::test]
    async fn canceled_call_retains_slot_permit_until_blocking_work_exits() {
        let slot_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_MCP_CALLS));
        let slot_notify = Arc::new(Notify::new());
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));

        let mut permits = Vec::new();
        for _ in 0..(MAX_CONCURRENT_MCP_CALLS - 1) {
            permits.push(Arc::clone(&slot_sem).try_acquire_owned().unwrap());
        }
        let permit_1 = Arc::clone(&slot_sem).try_acquire_owned().unwrap();
        let slot_1 = Arc::new(SlotPermit::new(permit_1, Arc::clone(&slot_notify)));
        let slot_for_blocking = Arc::clone(&slot_1);
        let cancel_1 = CancelToken::new();
        let cancel_for_blocking = cancel_1.clone();
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);

        let blocking_handle = tokio::task::spawn_blocking(move || {
            let _slot = slot_for_blocking;
            entered_c.wait();
            release_c.wait();
            assert!(cancel_for_blocking.is_canceled());
        });
        entered.wait();

        let id_1 = json!(1);
        let canon_1 = CanonicalRequestId::from_value(&id_1).unwrap();
        let mut active = vec![ActiveCall {
            id: id_1,
            canon_id: canon_1.clone(),
            commit_boundary: CommitBoundary::new(),
            cancel_token: cancel_1.clone(),
            delete_barrier: None,
            evidence_read_scopes: None,
            fut: Box::pin(async move {
                let _s = slot_1;
                std::future::pending::<()>().await;
                Ok(json!({}))
            }),
        }];
        let mut pending = VecDeque::from([Request {
            id: json!(5),
            canon_id: CanonicalRequestId::Unsigned(5),
            method: "tools/call".into(),
            params: Some(json!({"name": "pleb_status", "arguments": {}})),
            bytes: 64,
        }]);

        // Cancel call 1 while its blocking extraction is paused at the barrier.
        cancel_active_or_pending(&canon_1, &mut active, &mut pending);
        assert!(active.is_empty());
        assert!(cancel_1.is_canceled());
        assert_eq!(slot_sem.available_permits(), 0);

        let dir = format!("/tmp/pleb-t-{}-slot-cancel", std::process::id());
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = Arc::new(
            RuntimeContext::new(crate::runtime::RuntimeConfig {
                state_dir: std::path::PathBuf::from(&dir),
                use_daemon: false,
                ..Default::default()
            })
            .unwrap(),
        );
        let (tx, _rx) = mpsc::channel(4);
        let replies = ReplySink {
            tx,
            progress: Arc::default(),
        };
        let mut proto = Some("2025-11-25");

        // Call 5 MUST remain blocked in pending because canceled call 1 still holds its slot.
        let blocked = admit_runnable(
            &ctx,
            &mut proto,
            &mut pending,
            &mut active,
            &replies,
            &slot_sem,
            &slot_notify,
        )
        .await
        .unwrap();
        assert!(blocked);
        assert_eq!(pending.len(), 1);
        assert!(active.is_empty());

        // Release barrier so blocking work exits and frees the slot permit.
        let notified = slot_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        release.wait();
        blocking_handle.await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .unwrap();
        assert_eq!(slot_sem.available_permits(), 1);

        let blocked = admit_runnable(
            &ctx,
            &mut proto,
            &mut pending,
            &mut active,
            &replies,
            &slot_sem,
            &slot_notify,
        )
        .await
        .unwrap();
        assert!(!blocked);
        assert!(pending.is_empty());
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, json!(5));
        let _ = std::fs::remove_dir_all(&dir);
        drop(permits);
    }

    #[tokio::test]
    async fn dispatch_waits_for_held_slot_before_initialize_with_open_stdin_and_eof() {
        let init_line = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "slot-test", "version": "1.0"}
            }
        })
        .to_string();

        for (tag, close_stdin) in [("open", false), ("eof", true)] {
            let dir = format!("/tmp/pleb-t-{}-slot-init-{tag}", std::process::id());
            let _ = std::fs::remove_dir_all(&dir);
            let ctx = Arc::new(
                RuntimeContext::new(crate::runtime::RuntimeConfig {
                    state_dir: std::path::PathBuf::from(&dir),
                    use_daemon: false,
                    ..Default::default()
                })
                .unwrap(),
            );
            let slot_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_MCP_CALLS));
            let slot_notify = Arc::new(Notify::new());
            // Hold 1 of 4 slots simulating a canceled `pleb_extract` still exiting.
            let held = SlotPermit::new(
                Arc::clone(&slot_sem).try_acquire_owned().unwrap(),
                Arc::clone(&slot_notify),
            );
            let (in_tx, in_rx) = mpsc::channel(4);
            let (out_tx, mut out_rx) = mpsc::channel(4);
            let replies = ReplySink {
                tx: out_tx,
                progress: Arc::default(),
            };
            let task = tokio::spawn(dispatch_with_slots(
                ctx,
                in_rx,
                replies,
                None,
                Arc::clone(&slot_sem),
                Arc::clone(&slot_notify),
            ));

            in_tx.send(Ok(decode(&init_line).unwrap())).await.unwrap();
            let mut open_tx = Some(in_tx);
            if close_stdin {
                open_tx.take();
            }

            // `initialize` must stay blocked while 1/4 slots is still held.
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(80), out_rx.recv())
                    .await
                    .is_err(),
                "initialize must wait for canceled call holding 1/4 slots (case={tag})"
            );

            // Releasing the held permit must wake `dispatch` with no further stdin input.
            drop(held);
            let (id, res) = tokio::time::timeout(std::time::Duration::from_secs(2), out_rx.recv())
                .await
                .expect("initialize reply after permit release")
                .expect("channel open");
            assert_eq!(id, json!(9));
            assert!(res.is_ok(), "{res:?}");
            assert_eq!(slot_sem.available_permits(), MAX_CONCURRENT_MCP_CALLS);

            drop(open_tx);
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .expect("dispatch exited cleanly")
                .unwrap()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn dispatch_wakes_queued_tool_call_on_permit_release_without_further_stdin() {
        let dir = format!("/tmp/pleb-t-{}-slot-wake", std::process::id());
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = Arc::new(
            RuntimeContext::new(crate::runtime::RuntimeConfig {
                state_dir: std::path::PathBuf::from(&dir),
                use_daemon: false,
                ..Default::default()
            })
            .unwrap(),
        );
        let slot_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_MCP_CALLS));
        let slot_notify = Arc::new(Notify::new());
        let mut held: Vec<SlotPermit> = (0..MAX_CONCURRENT_MCP_CALLS)
            .map(|_| {
                SlotPermit::new(
                    Arc::clone(&slot_sem).try_acquire_owned().unwrap(),
                    Arc::clone(&slot_notify),
                )
            })
            .collect();

        let (in_tx, in_rx) = mpsc::channel(4);
        let (out_tx, mut out_rx) = mpsc::channel(4);
        let replies = ReplySink {
            tx: out_tx,
            progress: Arc::default(),
        };
        let task = tokio::spawn(dispatch_with_slots(
            ctx,
            in_rx,
            replies,
            Some("2025-11-25"),
            Arc::clone(&slot_sem),
            Arc::clone(&slot_notify),
        ));

        let call_line = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": {"name": "pleb_status", "arguments": {}}
        })
        .to_string();
        in_tx.send(Ok(decode(&call_line).unwrap())).await.unwrap();

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), out_rx.recv())
                .await
                .is_err(),
            "queued call must wait while all slots are held"
        );

        // Release one slot via `SlotPermit::drop` (verifying permit drops BEFORE notify).
        drop(held.pop());
        let (id, res) = tokio::time::timeout(std::time::Duration::from_secs(2), out_rx.recv())
            .await
            .expect("queued call must wake and reply with no further stdin")
            .expect("channel open");
        assert_eq!(id, json!(42));
        assert!(res.is_ok(), "{res:?}");

        drop(held);
        drop(in_tx);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("dispatch exited cleanly")
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
