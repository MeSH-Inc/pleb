//! Each session owns one frame reader, one serial dispatcher and one writer.
//! Dropping the dispatcher drops the in-flight tool future, including transport guards.
use std::collections::VecDeque;
use std::io::{self, BufRead};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite};
use tokio::sync::mpsc;

use super::{
    call_tool, emits_structured_content, plan_request, protocol_request, write_json_error,
    write_json_result, EvidenceActionKind, RpcError, ToolCall, WireBudget, MAX_MCP_LINE_BYTES,
};
use crate::arguments::fetch::{public_batch_exclusions, BatchItemArguments};
use crate::context::RuntimeContext;
use crate::schema::{mcp_input_property_keys, SchemaOperation};

const MAX_MCP_ID_BYTES: usize = 1024;
const MAX_PENDING: usize = 32;
const MAX_PENDING_BYTES: usize = 2 * MAX_MCP_LINE_BYTES;

#[derive(Default)]
struct Frame {
    bytes: Vec<u8>,
    oversized: bool,
}

impl Frame {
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
    method: String,
    params: Option<Value>,
    bytes: usize,
}

type Reply = (Value, std::result::Result<Value, RpcError>);

enum Incoming {
    Work(Request),
    Cancel(Value),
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
            .then_some(Incoming::Cancel(target));
    }
    let id = id?;
    if method.starts_with("notifications/") {
        return None;
    }
    if method == "ping" {
        return Some(Incoming::Immediate((id, Ok(json!({})))));
    }
    Some(Incoming::Work(Request {
        id,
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

async fn write_replies(
    mut writer: impl AsyncWrite + Unpin,
    mut rx: mpsc::Receiver<Reply>,
) -> Result<()> {
    while let Some((id, result)) = rx.recv().await {
        match result {
            Ok(result) => write_json_result(&mut writer, id, result).await?,
            Err(err) => write_json_error(&mut writer, id, err.code, err.message).await?,
        }
    }
    Ok(())
}

async fn dispatch(
    ctx: Arc<RuntimeContext>,
    mut rx: mpsc::Receiver<Input>,
    replies: mpsc::Sender<Reply>,
) -> Result<()> {
    let mut protocol = None;
    let mut pending = VecDeque::<Request>::new();
    loop {
        let current = match pending.pop_front() {
            Some(request) => request,
            None => match rx.recv().await.transpose()? {
                Some(Incoming::Work(request)) => request,
                Some(Incoming::Immediate(reply)) => {
                    replies.send(reply).await?;
                    continue;
                }
                Some(Incoming::Cancel(_)) => continue,
                None => return Ok(()),
            },
        };

        let Request {
            id, method, params, ..
        } = current;
        if method != "tools/call" {
            let result = protocol_request(&ctx, &method, params.as_ref(), &mut protocol);
            replies.send((id, result)).await?;
            continue;
        }
        let (plan, output) = match plan_request(&ctx, params.as_ref()) {
            Ok(plan) => plan,
            Err(err) => {
                replies.send((id, Err(err))).await?;
                continue;
            }
        };
        // Delete hands its commit to a blocking worker. Once dispatched, return
        // its actual outcome. Capture commits synchronously after its last await.
        let irreversible =
            matches!(&plan, ToolCall::Evidence(args) if args.action == EvidenceActionKind::Delete);
        let budget = WireBudget {
            id: &id,
            structured: emits_structured_content(protocol),
        };
        let call = call_tool(&ctx, budget, plan, output);
        tokio::pin!(call);
        loop {
            // A ready result wins. Only control messages can overtake a pending call.
            let next = tokio::select! {
                biased;
                result = &mut call => {
                    replies.send((id.clone(), result)).await?;
                    break;
                }
                next = rx.recv() => next.transpose()?,
            };
            match next {
                None => {
                    // Piped clients close stdin before collecting their replies.
                    replies.send((id.clone(), call.await)).await?;
                    break;
                }
                Some(Incoming::Immediate(reply)) => replies.send(reply).await?,
                Some(Incoming::Cancel(target)) if target == id => {
                    if !irreversible {
                        break;
                    }
                }
                Some(Incoming::Cancel(id)) => {
                    pending.retain(|r| r.method != "tools/call" || r.id != id);
                }
                Some(Incoming::Work(request)) => {
                    if pending.len() >= MAX_PENDING
                        || pending.iter().map(|r| r.bytes).sum::<usize>() + request.bytes
                            > MAX_PENDING_BYTES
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
}

async fn serve_session(
    ctx: Arc<RuntimeContext>,
    requests: mpsc::Receiver<Input>,
    writer: impl AsyncWrite + Unpin,
) -> Result<()> {
    mcp_input_property_keys(SchemaOperation::Fetch);
    public_batch_exclusions();
    BatchItemArguments::override_names();
    let (replies, output) = mpsc::channel(8);
    let result = tokio::try_join!(
        dispatch(Arc::clone(&ctx), requests, replies),
        write_replies(writer, output)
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
    std::thread::Builder::new()
        .name("mcp-stdin".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut frame = Frame::default();
            while !tx.is_closed() {
                let (len, message) = match stdin.fill_buf() {
                    Ok(chunk) => frame.feed(chunk),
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
                }
                if len == 0 {
                    break;
                }
            }
        })?;
    serve_session(ctx, rx, tokio::io::stdout()).await
}

pub async fn serve_io<R, W>(ctx: Arc<RuntimeContext>, reader: R, writer: W) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (tx, rx) = mpsc::channel(1);
    tokio::try_join!(read_frames(reader, tx), serve_session(ctx, rx, writer))?;
    Ok(())
}
