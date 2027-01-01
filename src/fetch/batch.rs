use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, Read};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::{Id, JoinSet};

use super::{
    failure_url, fetch_document, sanitize_diagnostic_origin, ContentOutcome, FetchError,
    FetchOptions, FetchOutput,
};
use crate::policy::BlockReason;
use crate::politeness::{OriginPoliteness, DEFAULT_MAX_CONCURRENT_PER_ORIGIN};
use crate::runtime::Acquisition;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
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
    /// Complete rendered feed part boundaries, for subsequent wire cuts.
    pub feed_ends: Option<Vec<crate::extract::FeedBoundary>>,
    #[serde(skip)]
    pub slice_origin: crate::extract::SliceOrigin,
    pub timing_ms: u64,
    pub content_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fragment_matched: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_outcome: Option<crate::extract::FocusOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_section: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find_result: Option<crate::extract::FindResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<crate::extract::ResourceDescriptor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<crate::extract::SectionMatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_gates: Vec<crate::extract::UiGateDescriptor>,
}

/// Selects the last complete feed boundary whose byte end fits within `limit`
/// and lies on a UTF-8 character boundary of `content`.
pub(crate) fn select_feed_boundary(
    content: &str,
    ends: &[crate::extract::FeedBoundary],
    limit: usize,
) -> (usize, Option<usize>) {
    let boundary = ends
        .iter()
        .rev()
        .find(|b| b.end <= limit && b.end <= content.len() && content.is_char_boundary(b.end));
    (
        boundary.map_or(0, |b| b.end),
        boundary.and_then(|b| b.next_offset),
    )
}

impl BatchItemSuccess {
    /// Computes the projected mutable fields for `limit_content` without cloning
    /// invariant arrays (`resources`, `ui_gates`, `find_result`).
    /// Returns `None` when `self.content` is absent or already fits within `limit`.
    #[doc(hidden)]
    pub fn project_content_limit(
        &self,
        limit: usize,
        markdown: bool,
    ) -> Option<(
        String,
        Vec<crate::extract::SectionMatch>,
        usize,
        Option<usize>,
    )> {
        let text = self.content.as_deref()?;
        if text.len() <= limit {
            return None;
        }
        let (content, retained_source_bytes, next_offset) = if let Some(ends) = &self.feed_ends {
            let (end, next_offset) = select_feed_boundary(text, ends, limit);
            (text[..end].to_string(), end, next_offset)
        } else {
            use crate::extract::{apply_projection_or_slice, ExtractOptions, OutputFormat};
            let cut = apply_projection_or_slice(
                text,
                &ExtractOptions {
                    max_bytes: Some(limit),
                    format: if markdown {
                        OutputFormat::Markdown
                    } else {
                        OutputFormat::Text
                    },
                    ..Default::default()
                },
            );
            let retained = cut.slice_origin.source_bytes;
            // Ignore a reopened fence, interior closing-fence rewrites, and synthetic markers.
            let origin = self.slice_origin;
            let displayed = cut.next_offset.unwrap_or(retained);
            let next = origin.source_offset_for_displayed(displayed);
            (
                cut.content,
                retained,
                (next > origin.start_offset
                    && (origin.total_bytes == 0 || next < origin.total_bytes))
                    .then_some(next),
            )
        };
        let mut sections = self.sections.clone();
        for section in &mut sections {
            section.retain_prefix(retained_source_bytes);
        }
        let content_bytes = content.len();
        let next_offset = if self.find_result.is_some() {
            None
        } else {
            next_offset
        };
        Some((content, sections, content_bytes, next_offset))
    }

    /// A final wire cut may be needed even after projection, due to JSON escaping.
    pub fn limit_content(&mut self, limit: usize, markdown: bool) {
        let Some((content, sections, content_bytes, next_offset)) =
            self.project_content_limit(limit, markdown)
        else {
            return;
        };
        self.content = Some(content);
        self.sections = sections;
        self.content_bytes = content_bytes;
        self.truncated = true;
        self.next_offset = next_offset;
        if let Some(ref mut find) = self.find_result {
            find.expanded = false;
        }
    }
}

/// Search hit metadata preserved on a failed search-and-read item so paid search
/// snippets are not lost when a target blocks, times out, or fails to fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchSnippetFallback {
    pub title: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_snippets: Vec<String>,
    pub origin_verified: bool,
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
    /// The file pleb could not read, saved for other tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_file: Option<Box<crate::artifacts::StagedArtifact>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_snippet: Option<SearchSnippetFallback>,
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
                author: out.author,
                published_date: out.published_date,
                strategy: out.strategy,
                content_outcome: out.content_outcome,
                acquired_sha256: out.acquired_sha256,
                escalated: out.escalated,
                cached: out.cached,
                truncated: out.truncated,
                next_offset: out.next_offset,
                feed_ends: (!metadata_only).then_some(out.feed_ends).flatten(),
                slice_origin: out.slice_origin,
                timing_ms: out.timing_ms,
                content_bytes: out.content_bytes,
                focus_outcome: out.focus_outcome,
                focus_section: out.focus_section,
                find_result: out.find_result,
                warning: out.warning,
                fragment_matched: out.fragment_matched,
                omitted_fields: out.omitted_fields,
                content: (!metadata_only).then_some(out.content),
                resources: out.resources,
                sections: out.sections,
                ui_gates: out.ui_gates,
            })),
            Err(err) => {
                let safe = failure_url(url);
                let err = if safe != url {
                    super::sanitize_public_capture_error(err)
                } else {
                    err
                };
                Self::Failure(BatchItemFailure {
                    url: safe,
                    ok: false,
                    error: err.to_string(),
                    kind: err.kind().to_string(),
                    block_reason: err.block_reason(),
                    exit_code: err.exit_code().clamp(1, 255) as u8,
                    saved_file: err.saved_file().cloned().map(Box::new),
                    search_snippet: None,
                })
            }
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

const MAX_BATCH_URL_LINE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct BatchRequest {
    pub url: String,
    pub fetch: FetchOptions,
    pub metadata_only: bool,
}

#[derive(Debug, Default)]
pub struct BatchSummary {
    pub total: usize,
    pub succeeded: usize,
    pub failure_codes: HashSet<u8>,
}

impl BatchSummary {
    fn record(&mut self, item: &BatchItemResult) {
        self.total += 1;
        match item {
            BatchItemResult::Success(_) => self.succeeded += 1,
            BatchItemResult::Failure(failure) => {
                self.failure_codes.insert(failure.exit_code);
            }
        }
    }

    pub fn exit_code(&self) -> u8 {
        match self.succeeded {
            _ if self.total == 0 => 1,
            count if count == self.total => 0,
            0 if self.failure_codes.len() == 1 => {
                self.failure_codes.iter().copied().next().unwrap_or(1)
            }
            0 => 1,
            _ => 4,
        }
    }
}

pub fn batch_exit_code(results: &[BatchItemResult]) -> u8 {
    let mut summary = BatchSummary::default();
    for item in results {
        summary.record(item);
    }
    summary.exit_code()
}

impl BatchFetchOptions {
    pub fn requests(self, urls: Vec<String>) -> impl Iterator<Item = BatchRequest> {
        urls.into_iter().map(move |url| BatchRequest {
            url,
            fetch: self.fetch.clone(),
            metadata_only: self.metadata_only,
        })
    }
}

pub enum BatchRequestSource {
    Channel(mpsc::Receiver<io::Result<BatchRequest>>),
    Buffered(
        std::vec::IntoIter<BatchRequest>,
        mpsc::Receiver<io::Result<BatchRequest>>,
    ),
    List(std::vec::IntoIter<BatchRequest>),
}

impl BatchRequestSource {
    pub fn from_requests(requests: impl IntoIterator<Item = BatchRequest>) -> Self {
        Self::List(requests.into_iter().collect::<Vec<_>>().into_iter())
    }

    /// Count short, already supplied pipes without waiting for an interactive
    /// producer to close stdin. Both lookahead time and queued URLs are bounded.
    pub async fn preview_stdin(self) -> io::Result<(Self, Option<usize>)> {
        let Self::Channel(mut rx) = self else {
            return Ok((self, None));
        };
        let mut pending = Vec::new();
        let Some(first) = rx.recv().await else {
            return Ok((Self::List(pending.into_iter()), Some(0)));
        };
        pending.push(first?);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(15);
        while pending.len() <= 512 {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(request)) => pending.push(request?),
                Ok(None) => {
                    let len = pending.len();
                    return Ok((Self::List(pending.into_iter()), Some(len)));
                }
                Err(_) => break,
            }
        }
        Ok((Self::Buffered(pending.into_iter(), rx), None))
    }

    fn buffered(&self) -> usize {
        match self {
            Self::Channel(rx) => rx.len(),
            Self::Buffered(iter, rx) => iter.len() + rx.len(),
            Self::List(iter) => iter.len(),
        }
    }

    async fn next(&mut self) -> Option<io::Result<BatchRequest>> {
        match self {
            Self::Channel(receiver) => receiver.recv().await,
            Self::Buffered(iter, rx) => match iter.next() {
                Some(request) => Some(Ok(request)),
                None => rx.recv().await,
            },
            Self::List(iter) => iter.next().map(Ok),
        }
    }
}

/// Bridge blocking stdin to a bounded queue with room for the preview.
/// A dedicated reader avoids making Tokio runtime shutdown wait for stdin EOF
/// after the output pipe closes.
pub fn batch_stdin_requests(
    fetch: FetchOptions,
    metadata_only: bool,
) -> io::Result<BatchRequestSource> {
    let mut stdin = {
        use std::os::fd::AsFd;
        // The standard stdin wrapper treats EBADF as EOF.
        let descriptor = io::stdin().as_fd().try_clone_to_owned()?;
        io::BufReader::new(std::fs::File::from(descriptor))
    };
    let (sender, receiver) = mpsc::channel(512);
    std::thread::Builder::new()
        .name("batch-stdin".to_string())
        .spawn(move || {
            let mut line = Vec::new();
            while !sender.is_closed() {
                match read_batch_url_line(&mut stdin, &mut line) {
                    Ok(Some(url)) if url.is_empty() || url.starts_with('#') => {}
                    Ok(Some(url)) => {
                        let request = BatchRequest {
                            url: url.to_owned(),
                            fetch: fetch.clone(),
                            metadata_only,
                        };
                        if sender.blocking_send(Ok(request)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = sender.blocking_send(Err(error));
                        break;
                    }
                }
            }
        })?;
    Ok(BatchRequestSource::Channel(receiver))
}

fn read_batch_url_line<'a>(
    reader: &mut impl BufRead,
    line: &'a mut Vec<u8>,
) -> io::Result<Option<&'a str>> {
    line.clear();
    let count = (&mut *reader)
        .take((MAX_BATCH_URL_LINE_BYTES + 1) as u64)
        .read_until(b'\n', line)?;
    if count == 0 {
        return Ok(None);
    }
    // A CR at the limit may be the first byte of the line ending.
    if count > MAX_BATCH_URL_LINE_BYTES && line.ends_with(b"\r") {
        reader.take(1).read_until(b'\n', line)?;
    }
    let bytes = line.strip_suffix(b"\n").unwrap_or(line);
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    if bytes.len() > MAX_BATCH_URL_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("stdin URL line exceeded {MAX_BATCH_URL_LINE_BYTES} bytes"),
        ));
    }
    std::str::from_utf8(bytes)
        .map(|url| Some(url.trim()))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub async fn fetch_batch<F>(
    ctx: Arc<dyn Acquisition>,
    urls: Vec<String>,
    options: BatchFetchOptions,
    on_complete: F,
) -> Vec<(usize, BatchItemResult)>
where
    F: FnMut(usize, &BatchItemResult),
{
    let concurrency = options.concurrency;
    fetch_batch_requests(ctx, options.requests(urls), concurrency, on_complete).await
}

pub async fn fetch_batch_requests<F>(
    ctx: Arc<dyn Acquisition>,
    requests: impl IntoIterator<Item = BatchRequest>,
    concurrency: usize,
    mut on_complete: F,
) -> Vec<(usize, BatchItemResult)>
where
    F: FnMut(usize, &BatchItemResult),
{
    let mut collected = Vec::new();
    run_batch(
        ctx,
        BatchRequestSource::from_requests(requests),
        concurrency,
        |index, item, _| {
            on_complete(index, &item);
            collected.push((index, item));
            Ok(())
        },
    )
    .await
    .expect("infallible request source and completion sink");
    collected
}

/// The third callback argument counts other queued and in-flight requests.
pub async fn fetch_batch_stream_with_pending<F>(
    ctx: Arc<dyn Acquisition>,
    requests: BatchRequestSource,
    concurrency: usize,
    mut on_complete: F,
) -> io::Result<BatchSummary>
where
    F: FnMut(usize, &BatchItemResult, usize) -> io::Result<()>,
{
    run_batch(ctx, requests, concurrency, |index, item, outstanding| {
        on_complete(index, &item, outstanding)
    })
    .await
}

struct QueuedRequest {
    index: usize,
    origin: Option<String>,
    request: BatchRequest,
}

struct ActiveRequest {
    index: usize,
    origin: Option<String>,
    diagnostic_url: Arc<String>,
}

impl QueuedRequest {
    // This is only a scheduling hint for the requested URL. Transport owns
    // the shared permit and delay for every actual hop, including redirects.
    fn ready(&self, active: &HashMap<Id, ActiveRequest>) -> bool {
        self.origin.is_none()
            || active.values().filter(|a| a.origin == self.origin).count()
                < DEFAULT_MAX_CONCURRENT_PER_ORIGIN
    }
}

async fn run_batch(
    ctx: Arc<dyn Acquisition>,
    mut requests: BatchRequestSource,
    concurrency: usize,
    mut on_complete: impl FnMut(usize, BatchItemResult, usize) -> io::Result<()>,
) -> io::Result<BatchSummary> {
    // Set-Cookie rotation through the shared authenticated jar requires serial execution.
    let concurrency = if ctx.is_authenticated() {
        1
    } else {
        concurrency.clamp(1, 16)
    };
    let mut summary = BatchSummary::default();
    let mut next_index = 0;
    let batch_group_id = crate::history::mint_group_id(crate::history::now_epoch_ms());
    let mut workers = JoinSet::new();
    let mut pending = HashMap::new();
    // Retain a bounded prefix even if a pipe supplies only one busy origin.
    // Never read ahead of a serial (particularly authenticated) operation.
    let mut queued: VecDeque<QueuedRequest> = VecDeque::new();
    let lookahead = 2 * concurrency;
    let mut input_closed = false;

    let result = loop {
        if input_closed && workers.is_empty() && queued.is_empty() {
            break Ok(summary);
        }
        let can_read = !input_closed && queued.len() < lookahead;
        if workers.len() < concurrency && !queued.is_empty() {
            // Prefer another origin while one is saturated. If the entire
            // visible prefix is busy, let the oldest job use a spare worker.
            // It can hit the cache, redirect or start projecting while the
            // transport continues to limit simultaneous network requests.
            let choice = queued
                .iter()
                .position(|request| request.ready(&pending))
                .or_else(|| (!can_read).then_some(0));
            if let Some(position) = choice {
                let QueuedRequest {
                    index,
                    origin,
                    request,
                } = queued.remove(position).expect("position in the queue");
                let ctx = Arc::clone(&ctx);
                let diagnostic_url = Arc::new(if ctx.is_authenticated() {
                    sanitize_diagnostic_origin(&request.url)
                } else {
                    request.url.clone()
                });
                let failure_url = Arc::clone(&diagnostic_url);
                let mut fetch_opts = request.fetch;
                if fetch_opts.history_group_id.is_none() {
                    fetch_opts.history_group_id = Some(batch_group_id.clone());
                }
                fetch_opts.history_batch_index = Some(index);
                let worker = workers.spawn(crate::work::inherit(async move {
                    let result = fetch_document(&ctx, &request.url, &fetch_opts).await;
                    BatchItemResult::from_result(&diagnostic_url, result, request.metadata_only)
                }));
                pending.insert(
                    worker.id(),
                    ActiveRequest {
                        index,
                        origin,
                        diagnostic_url: failure_url,
                    },
                );
                continue;
            }
        }
        tokio::select! {
            biased;
            joined = workers.join_next_with_id(), if !workers.is_empty() => {
                let (id, item) = match joined.expect("worker set is nonempty") {
                    Ok((id, item)) => (id, Some(item)),
                    Err(error) => (error.id(), None),
                };
                let ActiveRequest { index, diagnostic_url, .. } =
                    pending.remove(&id).expect("worker has an input");
                let item = item.unwrap_or_else(|| BatchItemResult::Failure(BatchItemFailure {
                    url: failure_url(&diagnostic_url),
                    ok: false,
                    error: "batch worker task failed unexpectedly".to_string(),
                    kind: "runtime_error".to_string(),
                    block_reason: None,
                    exit_code: 1,
                    saved_file: None,
                    search_snippet: None,
                }));
                summary.record(&item);
                let outstanding = pending.len() + queued.len() + requests.buffered();
                if let Err(error) = on_complete(index, item, outstanding) {
                    break Err(error);
                }
            }
            request = requests.next(), if can_read && workers.len() < concurrency => {
                let request = match request {
                    Some(Ok(request)) => request,
                    Some(Err(error)) => break Err(error),
                    None => {
                        input_closed = true;
                        continue;
                    }
                };
                let origin = if concurrency > DEFAULT_MAX_CONCURRENT_PER_ORIGIN {
                    url::Url::parse(&request.url)
                        .ok()
                        .and_then(|url| OriginPoliteness::origin_key_for_url(&url))
                } else {
                    None
                };
                queued.push_back(QueuedRequest { index: next_index, origin, request });
                next_index += 1;
            }
        }
    };
    drop(requests);
    workers.shutdown().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{FindMatch, FindResult, SliceOrigin};

    #[test]
    fn limit_content_clears_find_expanded_and_next_offset() {
        let long_excerpt = "Matching paragraph content for expanded --find excerpt. ".repeat(10);
        let mut item = BatchItemSuccess {
            url: "https://example.com/doc".to_string(),
            ok: true,
            final_url: "https://example.com/doc".to_string(),
            representation_url: None,
            status_code: 200,
            content_type: Some("text/html; charset=utf-8".to_string()),
            title: Some("Doc".to_string()),
            author: None,
            published_date: None,
            strategy: "http1".to_string(),
            content_outcome: ContentOutcome::Complete,
            acquired_sha256: "0".repeat(64),
            escalated: false,
            cached: false,
            truncated: false,
            next_offset: None,
            feed_ends: None,
            slice_origin: SliceOrigin {
                source_bytes: long_excerpt.len(),
                ..Default::default()
            },
            timing_ms: 1,
            content_bytes: long_excerpt.len(),
            warning: None,
            fragment_matched: None,
            omitted_fields: Vec::new(),
            focus_outcome: None,
            focus_section: None,
            find_result: Some(FindResult {
                digest: Some("0".repeat(64)),
                checked_scope: "clean".to_string(),
                complete: true,
                certified_absent: false,
                total_matches: 1,
                expanded: true,
                matches: vec![FindMatch {
                    section: Some("Overview".to_string()),
                    snippet: "Matching paragraph content".to_string(),
                }],
                terms: Vec::new(),
            }),
            content: Some(long_excerpt.clone()),
            resources: Vec::new(),
            sections: Vec::new(),
            ui_gates: Vec::new(),
        };

        // No cut when within limit preserves expanded=true.
        item.limit_content(long_excerpt.len() + 10, true);
        assert!(!item.truncated);
        assert!(item.find_result.as_ref().unwrap().expanded);

        // Wire cut clears expanded and keeps next_offset=None.
        item.limit_content(64, true);
        assert!(item.truncated);
        assert_eq!(item.next_offset, None);
        assert!(item.content_bytes <= 64);
        assert!(
            !item.find_result.as_ref().unwrap().expanded,
            "wire cut must clear stale find_result.expanded"
        );
    }

    #[test]
    fn metadata_only_feed_batch_clears_feed_ends_and_guards_utf8_boundaries() {
        use crate::extract::{extract_document, ExtractOptions, FeedBoundary};

        let title = format!("{}ééé", "A".repeat(68));
        let rss = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel><title>{title}</title><link>https://example.org/</link><item><title>Entry</title><description>Body text</description></item></channel></rss>"#
        );
        let url = url::Url::parse("https://example.org/feed.xml").unwrap();
        let doc = extract_document(
            &rss,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        let feed_ends = doc
            .feed_ends
            .clone()
            .expect("RSS feed extraction should populate feed_ends");

        let out = FetchOutput {
            url: url.to_string(),
            final_url: url.to_string(),
            representation_url: None,
            status_code: 200,
            content_type: Some("application/rss+xml".into()),
            title: doc.title,
            author: None,
            published_date: None,
            content: doc.content,
            content_bytes: 0,
            strategy: "http1".into(),
            content_outcome: ContentOutcome::Complete,
            acquired_sha256: "0".repeat(64),
            escalated: false,
            cached: false,
            truncated: false,
            next_offset: None,
            feed_ends: Some(feed_ends),
            slice_origin: doc.slice_origin,
            pre_slice_sections: None,
            timing_ms: 1,
            warning: None,
            fragment_matched: None,
            omitted_fields: Vec::new(),
            focus_outcome: None,
            focus_section: None,
            find_result: None,
            resources: Vec::new(),
            sections: Vec::new(),
            ui_gates: Vec::new(),
            evidence: None,
            structure: None,
            history_projected_text_sha256: None,
            history_headings: Vec::new(),
            history_custody: crate::history::AcquisitionCustody::default(),
        };

        // 1. Metadata-only BatchItemResult clears stale feed_ends.
        let BatchItemResult::Success(mut meta_item) =
            BatchItemResult::from_result(url.as_str(), Ok(out), true)
        else {
            unreachable!()
        };
        assert!(meta_item.feed_ends.is_none());
        let manifest_text = format!("# {title}\n\nNo resources discovered.");
        meta_item.content_bytes = manifest_text.len();
        meta_item.content = Some(manifest_text.clone());
        meta_item.limit_content(79, true);
        assert!(meta_item.truncated);
        assert!(meta_item.content_bytes <= 79);

        // 2. Defensive guard: even if feed_ends points mid-codepoint (byte 71 inside `é`),
        // select_feed_boundary and limit_content never panic.
        let mut misaligned = meta_item;
        misaligned.content = Some(manifest_text.clone());
        misaligned.content_bytes = manifest_text.len();
        misaligned.truncated = false;
        assert!(!manifest_text.is_char_boundary(71));
        misaligned.feed_ends = Some(vec![
            FeedBoundary {
                end: 71,
                next_offset: Some(71),
            },
            FeedBoundary {
                end: 73,
                next_offset: Some(73),
            },
        ]);
        misaligned.limit_content(79, true);
        assert_eq!(misaligned.content.as_deref(), Some(""));
        assert_eq!(misaligned.content_bytes, 0);
        assert_eq!(misaligned.next_offset, None);
    }

    #[test]
    fn limit_content_preserves_continuation_after_rewritten_closing_fence() {
        use crate::extract::{apply_projection_or_slice, ExtractOptions};

        let tail = "\n0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ\n";
        let source = format!("> ~~~\n> line_alpha_0123456789\n> line_beta_0123456789\n> ~~~{tail}");
        let first = apply_projection_or_slice(
            &source,
            &ExtractOptions {
                offset: 6,
                ..Default::default()
            },
        );
        assert!(first.slice_origin.interior_rewrite.is_some());
        let rw = first.slice_origin.interior_rewrite.unwrap();
        let make_item = || BatchItemSuccess {
            url: "https://example.com/doc.md".to_string(),
            ok: true,
            final_url: "https://example.com/doc.md".to_string(),
            representation_url: None,
            status_code: 200,
            content_type: Some("text/markdown".to_string()),
            title: None,
            author: None,
            published_date: None,
            strategy: "http1".to_string(),
            content_outcome: ContentOutcome::Complete,
            acquired_sha256: "0".repeat(64),
            escalated: false,
            cached: false,
            truncated: false,
            next_offset: None,
            feed_ends: None,
            slice_origin: first.slice_origin,
            timing_ms: 1,
            content_bytes: first.content.len(),
            warning: None,
            fragment_matched: None,
            omitted_fields: Vec::new(),
            focus_outcome: None,
            focus_section: None,
            find_result: None,
            content: Some(first.content.clone()),
            resources: Vec::new(),
            sections: Vec::new(),
            ui_gates: Vec::new(),
        };

        // Cut before rewritten closing fence.
        let mut before_item = make_item();
        let cap_before = first.slice_origin.prefix_bytes + 32;
        before_item.limit_content(cap_before, true);
        let next_before = before_item.next_offset.expect("next_offset before closer");
        assert!(next_before > first.slice_origin.start_offset);
        assert!(next_before < first.slice_origin.start_offset + rw.orig_body_len);

        // Cut after rewritten closing fence inside the tail.
        let mut after_item = make_item();
        let cap_after = first.slice_origin.prefix_bytes + rw.rw_tail_rel + 28;
        after_item.limit_content(cap_after, true);
        let next = after_item.next_offset.expect("next_offset after closer");
        let resumed = apply_projection_or_slice(
            &source,
            &ExtractOptions {
                offset: next,
                ..Default::default()
            },
        );
        let kept_tail = after_item
            .content
            .as_deref()
            .unwrap()
            .split_once("~~~\n")
            .and_then(|(_, rest)| rest.split_once("~~~"))
            .map(|(_, t)| t.split("\n\n[...").next().unwrap())
            .unwrap();
        let expected_rem = tail.strip_prefix(kept_tail).expect("exact tail prefix");
        assert_eq!(resumed.content, expected_rem);
    }
}
