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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::Poll;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite};
use tokio::sync::mpsc;

use super::upgrade::{self, Progress, Upgrader};
use super::{
    call_tool, emits_structured_content, plan_request, protocol_request, write_json_error,
    write_json_line, write_json_result, EvidenceActionKind, FetchToolPlan, RpcError, ToolCall,
    WireBudget, MAX_MCP_LINE_BYTES,
};
use crate::context::RuntimeContext;

const MAX_MCP_ID_BYTES: usize = 1024;
const MAX_CONCURRENT_MCP_CALLS: usize = 4;
const MAX_PENDING: usize = 32;
const MAX_PENDING_BYTES: usize = 2 * MAX_MCP_LINE_BYTES;

/// Exact JSON-RPC 2.0 request identifier preserving type distinction
/// (`2` as `Unsigned(2)` != `"2"` as `String("2")` != `2.0`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CanonicalRequestId {
    String(String),
    Unsigned(u64),
    Signed(i64),
    Other(String),
}

impl CanonicalRequestId {
    fn from_value(value: &Value) -> Self {
        if let Some(s) = value.as_str() {
            Self::String(s.to_owned())
        } else if let Some(u) = value.as_u64() {
            Self::Unsigned(u)
        } else if let Some(i) = value.as_i64() {
            Self::Signed(i)
        } else {
            Self::Other(serde_json::to_string(value).unwrap_or_default())
        }
    }
}

/// Atomic one-way `Cancellable -> Committed` marker shared between the
/// dispatcher and mutating evidence calls (`capture` and `delete`).
#[derive(Clone, Default)]
pub(super) struct CommitBoundary(Arc<AtomicBool>);

impl CommitBoundary {
    pub(super) fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub(super) fn mark_committed(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(super) fn is_committed(&self) -> bool {
        self.0.load(Ordering::Acquire)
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
            Some(Incoming::Immediate(error(
                Value::Null,
                -32600,
                format!("invalid request: message exceeded {MAX_MCP_LINE_BYTES} byte limit"),
            )))
        } else if let Ok(line) = std::str::from_utf8(&frame.bytes) {
            decode(line)
        } else {
            Some(Incoming::Immediate(error(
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
    Immediate(Reply),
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
    let invalid = |code, message| Some(Incoming::Immediate(error(Value::Null, code, message)));
    if line.trim().is_empty() {
        return None;
    }
    let mut obj = match serde_json::from_str(line.trim()) {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return invalid(-32600, "invalid request: expected JSON object".into()),
        Err(err) => return invalid(-32700, format!("parse error: {err}")),
    };
    let id = obj.remove("id");
    if id
        .as_ref()
        .is_some_and(|id| id.to_string().len() > MAX_MCP_ID_BYTES)
    {
        return invalid(
            -32600,
            format!("invalid request: 'id' exceeds {MAX_MCP_ID_BYTES} byte limit"),
        );
    }
    let Some(Value::String(method)) = obj.remove("method") else {
        return Some(Incoming::Immediate(error(
            id?,
            -32600,
            "invalid request: missing string method",
        )));
    };
    if method == "notifications/cancelled" && id.is_none() && obj.get("jsonrpc")? == "2.0" {
        let params = obj.get_mut("params")?.as_object_mut()?;
        if params
            .get("reason")
            .is_some_and(|reason| !reason.is_string())
        {
            return None;
        }
        let target = params.remove("requestId")?;
        return (target.is_string() || target.is_i64() || target.is_u64())
            .then(|| Incoming::Cancel(CanonicalRequestId::from_value(&target)));
    }
    let id = id?;
    if method.starts_with("notifications/") {
        return None;
    }
    if method == "ping" {
        return Some(Incoming::Immediate((id, Ok(json!({})))));
    }
    let canon_id = CanonicalRequestId::from_value(&id);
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
        if !active[pos].commit_boundary.is_committed() {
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
    let single_fetch_url = match &plan {
        ToolCall::Fetch(FetchToolPlan::Document {
            url: Some(url),
            plan,
        }) if !plan.passive_attach => Some(url.to_string()),
        _ => None,
    };
    let commit_boundary = CommitBoundary::new();
    let commit_for_call = commit_boundary.clone();
    let ctx_call = Arc::clone(ctx);
    let id_for_budget = id.clone();
    let structured = emits_structured_content(protocol);
    let fut: CallFuture = Box::pin(async move {
        let _origin_guard = match single_fetch_url.as_deref() {
            Some(url) => ctx_call.politeness.acquire_for_url(url).await,
            None => None,
        };
        let budget = WireBudget {
            id: &id_for_budget,
            structured,
        };
        call_tool(&ctx_call, budget, plan, commit_for_call).await
    });
    ActiveCall {
        id,
        canon_id,
        commit_boundary,
        delete_barrier,
        evidence_read_scopes,
        fut,
    }
}

async fn admit_runnable(
    ctx: &Arc<RuntimeContext>,
    protocol: &mut Option<&'static str>,
    pending: &mut VecDeque<Request>,
    active: &mut Vec<ActiveCall>,
    replies: &ReplySink,
) -> Result<()> {
    let mut idx = 0;
    while idx < pending.len() {
        let method = pending[idx].method.as_str();
        if method == "initialize" {
            if idx == 0 && active.is_empty() {
                let req = pending.pop_front().expect("index 0 exists");
                let result = protocol_request(ctx, &req.method, req.params.as_ref(), protocol);
                replies.send((req.id, result)).await?;
                continue;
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
        let blocked = active.len() >= MAX_CONCURRENT_MCP_CALLS || {
            let earlier = pending.make_contiguous();
            blocked_by_collection_barrier(&earlier[idx], &earlier[..idx], active)
        };
        if blocked {
            idx += 1;
            continue;
        }
        let req = pending.remove(idx).expect("index exists");
        match plan_request(ctx, req.params) {
            Ok(plan) => {
                active.push(build_active_call(
                    ctx,
                    *protocol,
                    req.id,
                    req.canon_id,
                    plan,
                ));
            }
            Err(err) => {
                replies.send((req.id, Err(err))).await?;
            }
        }
    }
    Ok(())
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
    mut rx: mpsc::Receiver<Input>,
    replies: ReplySink,
    mut protocol: Option<&'static str>,
) -> Result<()> {
    let mut received = 0;
    let mut pending = VecDeque::<Request>::new();
    let mut active = Vec::<ActiveCall>::new();
    let mut input_closed = false;

    loop {
        admit_runnable(&ctx, &mut protocol, &mut pending, &mut active, &replies).await?;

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
                next = rx.recv() => next.transpose()?,
            }
        } else if !active.is_empty() {
            // EOF received: drain every accepted active and queued call.
            let reply = poll_next_active(&mut active).await;
            replies.send(reply).await?;
            continue;
        } else {
            rx.recv().await.transpose()?
        };

        received += usize::from(next.is_some());
        match next {
            None => input_closed = true,
            Some(Incoming::Immediate(reply)) => replies.send(reply).await?,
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
    fn canonical_request_id_distinguishes_numeric_string_and_float() {
        let num = CanonicalRequestId::from_value(&json!(2));
        let txt = CanonicalRequestId::from_value(&json!("2"));
        let flt = CanonicalRequestId::from_value(&json!(2.0));
        let neg = CanonicalRequestId::from_value(&json!(-2));
        assert_ne!(num, txt);
        assert_ne!(num, flt);
        assert_ne!(txt, flt);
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
        let canon = CanonicalRequestId::from_value(&id);
        let mut active = vec![ActiveCall {
            id,
            canon_id: canon.clone(),
            commit_boundary: boundary.clone(),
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
        let uncommitted_canon = CanonicalRequestId::from_value(&uncommitted_id);
        let dropped_u = Arc::new(AtomicBool::new(false));
        let flag_u = DropFlag(Arc::clone(&dropped_u));
        active.push(ActiveCall {
            id: uncommitted_id,
            canon_id: uncommitted_canon.clone(),
            commit_boundary: CommitBoundary::new(),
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
}
