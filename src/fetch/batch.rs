use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::resources::host_semaphore;
use super::{
    fetch_document, parse_http_url, resolve_target_url, sanitize_diagnostic_origin, ContentOutcome,
    FetchError, FetchOptions, FetchOutput,
};
use crate::context::RuntimeContext;
use crate::policy::BlockReason;

#[derive(Debug, Clone, Serialize)]
pub struct BatchItemSuccess {
    pub url: String,
    pub ok: bool,
    pub final_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub representation_url: Option<String>,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub title: Option<String>,
    pub strategy: String,
    pub content_outcome: ContentOutcome,
    pub acquired_sha256: String,
    pub escalated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    #[serde(skip)]
    pub slice_origin: crate::extract::SliceOrigin,
    pub timing_ms: u64,
    pub content_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<crate::extract::ResourceDescriptor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<crate::extract::SectionMatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<crate::extract::WebMcpToolDescriptor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_gates: Vec<crate::extract::UiGateDescriptor>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchItemFailure {
    pub url: String,
    pub ok: bool,
    pub error: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<BlockReason>,
    pub exit_code: u8,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum BatchItemResult {
    Success(Box<BatchItemSuccess>),
    Failure(BatchItemFailure),
}

impl BatchItemResult {
    pub fn from_result(
        url: &str,
        res: std::result::Result<FetchOutput, FetchError>,
        metadata_only: bool,
    ) -> Self {
        match res {
            Ok(out) => Self::Success(Box::new(BatchItemSuccess {
                url: out.url,
                ok: true,
                final_url: out.final_url,
                representation_url: out.representation_url,
                status_code: out.status_code,
                content_type: out.content_type,
                title: out.title,
                strategy: out.strategy,
                content_outcome: out.content_outcome,
                acquired_sha256: out.acquired_sha256,
                escalated: out.escalated,
                cached: out.cached,
                truncated: out.truncated,
                next_offset: out.next_offset,
                slice_origin: out.slice_origin,
                timing_ms: out.timing_ms,
                content_bytes: out.content_bytes,
                warning: out.warning,
                content: (!metadata_only).then_some(out.content),
                resources: out.resources,
                sections: out.sections,
                tools: out.tools,
                ui_gates: out.ui_gates,
            })),
            Err(err) => Self::Failure(BatchItemFailure {
                url: url.to_string(),
                ok: false,
                error: err.to_string(),
                kind: err.kind().to_string(),
                block_reason: err.block_reason(),
                exit_code: err.exit_code().clamp(1, 255) as u8,
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BatchFetchOptions {
    pub fetch: FetchOptions,
    pub concurrency: usize,
    pub metadata_only: bool,
}

pub fn parse_batch_stdin(input: &str) -> Vec<String> {
    input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

pub fn batch_exit_code(results: &[BatchItemResult]) -> u8 {
    if results.is_empty() {
        return 1;
    }
    let mut successes = 0usize;
    let mut failure_codes: HashSet<u8> = HashSet::new();
    for item in results {
        match item {
            BatchItemResult::Success(_) => successes += 1,
            BatchItemResult::Failure(f) => {
                failure_codes.insert(f.exit_code);
            }
        }
    }
    if failure_codes.is_empty() {
        0
    } else if successes > 0 {
        4
    } else if failure_codes.len() == 1 {
        *failure_codes.iter().next().unwrap_or(&1)
    } else {
        1
    }
}

pub async fn fetch_batch<F>(
    ctx: Arc<RuntimeContext>,
    urls: Vec<String>,
    options: BatchFetchOptions,
    mut on_complete: F,
) -> Vec<(usize, BatchItemResult)>
where
    F: FnMut(usize, &BatchItemResult),
{
    if ctx.is_authenticated() {
        // Spec §4.1: serialize authenticated multi-URL batch requests through
        // the shared mutable jar so Set-Cookie rotation is deterministic.
        let mut collected = Vec::with_capacity(urls.len());
        for (idx, raw_url) in urls.into_iter().enumerate() {
            let res = fetch_document(&ctx, &raw_url, &options.fetch).await;
            let diag_url = sanitize_diagnostic_origin(&raw_url);
            let item = match res {
                Ok(out) => BatchItemResult::from_result(&raw_url, Ok(out), options.metadata_only),
                Err(err) => {
                    BatchItemResult::from_result(&diag_url, Err(err), options.metadata_only)
                }
            };
            on_complete(idx, &item);
            collected.push((idx, item));
        }
        return collected;
    }

    let concurrency = options.concurrency.clamp(1, 16);
    let global_sem = Arc::new(Semaphore::new(concurrency));
    let host_sems: Arc<Mutex<HashMap<String, Arc<Semaphore>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let fetch_opts = Arc::new(options.fetch);
    let metadata_only = options.metadata_only;

    let url_snapshots = urls.clone();
    let mut set = JoinSet::new();
    for (idx, raw_url) in urls.into_iter().enumerate() {
        let ctx_c = Arc::clone(&ctx);
        let global_c = Arc::clone(&global_sem);
        let host_sems_c = Arc::clone(&host_sems);
        let opts_c = Arc::clone(&fetch_opts);

        set.spawn(async move {
            let host_key = batch_host_key(&ctx_c, &raw_url, opts_c.apply_rewrites);
            let host_sem = host_semaphore(&host_sems_c, host_key);

            let _host_permit = host_sem
                .acquire_owned()
                .await
                .expect("host semaphore closed");
            let _global_permit = global_c
                .acquire_owned()
                .await
                .expect("global semaphore closed");

            let res = fetch_document(&ctx_c, &raw_url, &opts_c).await;
            let item = BatchItemResult::from_result(&raw_url, res, metadata_only);
            (idx, item)
        });
    }

    let mut collected = Vec::with_capacity(url_snapshots.len());
    let mut seen = vec![false; url_snapshots.len()];
    while let Some(joined) = set.join_next().await {
        if let Ok((idx, item)) = joined {
            if let Some(slot) = seen.get_mut(idx) {
                *slot = true;
            }
            on_complete(idx, &item);
            collected.push((idx, item));
        }
    }
    for (idx, raw_url) in url_snapshots.into_iter().enumerate() {
        if !seen[idx] {
            let item = BatchItemResult::Failure(BatchItemFailure {
                url: raw_url,
                ok: false,
                error: "batch worker task failed unexpectedly".to_string(),
                kind: "runtime_error".to_string(),
                block_reason: None,
                exit_code: 1,
            });
            on_complete(idx, &item);
            collected.push((idx, item));
        }
    }
    collected
}

fn batch_host_key(ctx: &RuntimeContext, raw_url: &str, apply_rewrites: bool) -> String {
    let Ok(parsed) = parse_http_url(raw_url) else {
        return "__invalid__".to_string();
    };
    let effective = resolve_target_url(ctx, &parsed, apply_rewrites);
    effective
        .host_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "__invalid__".to_string())
}
