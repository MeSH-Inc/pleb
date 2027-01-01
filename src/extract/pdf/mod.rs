use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::extract::markdown::demote_nested_headings;
use crate::extract::{floor_char_boundary, ExtractOptions, ExtractedDocument, OutputFormat};
use crate::policy::ContentOutcome;

mod containment;
mod sandbox;
mod structure;
pub use self::containment::*;
pub use self::sandbox::*;
use self::sandbox::{apply_worker_post_stdin_sandbox, apply_worker_rlimits};

pub const DEFAULT_PDF_MAX_RESPONSE_BYTES: usize = 20 * 1024 * 1024;
/// Real reports take about a millisecond per page, so the text limit usually applies first.
pub const MAX_PDF_PAGES: usize = 3_000;
pub const MAX_PDF_TEXT_BYTES: usize = 4 * 1024 * 1024;
pub const PDF_EXTRACT_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_CONCURRENT_PDF_WORKERS: usize = 2;
pub const MAX_PDF_WORKER_RSS_BYTES: u64 = 512 * 1024 * 1024;
pub const PDF_WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(100);

const MAX_WORKER_HEADER_BYTES: usize = 16 * 1024;
/// Room for the byte offset of every page, and for a title made of escaped characters.
const MAX_WORKER_META_BYTES: usize = 128 * 1024;
const MAX_OUTLINE_ITEMS: usize = 64;
const MAX_OUTLINE_DEPTH: usize = 3;

const WORKER_ENV_ALLOWLIST: &[&str] = &["PATH", "TMPDIR", "HOME", "LANG", "LC_ALL"];

static PDF_WORKER_SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();

fn worker_semaphore() -> &'static Arc<Semaphore> {
    PDF_WORKER_SEMAPHORE.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_PDF_WORKERS)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfWarningKind {
    OutputTruncated,
    PageCapExceeded,
    PartialPageErrors,
    ImageOnly,
    NoExtractableText,
    InvisibleTextSuppressed,
}

impl PdfWarningKind {
    /// `read` is the number of the last page that was read, out of `total`.
    fn message(self, read: usize, total: usize) -> String {
        let fixed = match self {
            Self::OutputTruncated => {
                return format!(
                    "PDF has {total} pages; its text reached the size limit on page {read} and the rest was omitted"
                );
            }
            Self::PageCapExceeded => {
                return format!(
                    "PDF has {total} pages; only the first {read} were read and the rest were omitted"
                );
            }
            Self::PartialPageErrors => {
                "one or more PDF pages could not be decoded and were omitted"
            }
            Self::ImageOnly => {
                "PDF appears to be image-only (scanned) with zero extractable text"
            }
            Self::NoExtractableText => {
                "PDF contained no extractable text in inspected pages"
            }
            Self::InvisibleTextSuppressed => {
                "suppressed invisible or concealed PDF text (e.g., 3 Tr, 0 Tf, off-CropBox, or white-on-white) on one or more pages; verify visually if this document contains scanned OCR overlays"
            }
        };
        fixed.to_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfWorkerError {
    Encrypted,
    ParseError,
    Timeout,
    WorkerFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PdfWorkerFormat {
    ProbeSandbox,
    Markdown,
    Text,
}

#[derive(Debug, Serialize, Deserialize)]
struct PdfWorkerRequestHeader {
    format: PdfWorkerFormat,
    max_pages: usize,
    max_text_bytes: usize,
    #[serde(default)]
    strip_concealed_unicode: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PdfWorkerResponseMeta {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sandbox_probe: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layout: Option<structure::Layout>,
    #[serde(default)]
    title: Option<String>,
    ok: bool,
    #[serde(default)]
    error: Option<PdfWorkerError>,
    #[serde(default)]
    page_count: usize,
    #[serde(default)]
    inspected_pages: usize,
    #[serde(default)]
    extracted_text_chars: usize,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    has_incomplete_pages: bool,
    #[serde(default)]
    outcome: Option<ContentOutcome>,
    #[serde(default)]
    warning_kind: Option<PdfWarningKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    page_starts: Vec<(usize, usize)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    document_tail_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sandbox_posture: Option<PdfSandboxPosture>,
}

#[derive(Debug)]
struct PdfWorkerResponse {
    meta: PdfWorkerResponseMeta,
    content: String,
}

#[derive(Debug, Clone)]
pub struct PdfExtractionResult {
    pub document: ExtractedDocument,
    pub content_outcome: ContentOutcome,
    pub warning_kind: Option<PdfWarningKind>,
    pub page_count: usize,
    pub(crate) page_starts: Vec<(usize, usize)>,
    pub(crate) document_tail_start: Option<usize>,
    pub sandbox_posture: Option<PdfSandboxPosture>,
}

pub fn resolve_pdf_worker_executable(override_exe: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = override_exe {
        if !path.as_os_str().is_empty() {
            return Ok(path.to_path_buf());
        }
    }
    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    if exe
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "deps")
    {
        bail!(
            "refusing to spawn Cargo test binary {} as PDF worker; set RuntimeConfig::pdf_worker_executable",
            exe.display()
        );
    }
    Ok(exe)
}

pub async fn extract_pdf_supervised(
    pdf_bytes: &[u8],
    options: &ExtractOptions,
    worker_executable: Option<&Path>,
) -> std::result::Result<PdfExtractionResult, PdfWorkerError> {
    extract_pdf_for_document(
        pdf_bytes,
        options,
        worker_executable,
        &super::ProjectionContext::default(),
    )
    .await
}

pub(crate) async fn extract_pdf_for_document(
    pdf_bytes: &[u8],
    options: &ExtractOptions,
    worker_executable: Option<&Path>,
    proj_ctx: &super::ProjectionContext,
) -> std::result::Result<PdfExtractionResult, PdfWorkerError> {
    extract_pdf_worker(
        pdf_bytes,
        options,
        worker_executable,
        PDF_EXTRACT_TIMEOUT,
        MAX_PDF_WORKER_RSS_BYTES,
        proj_ctx,
    )
    .await
}

pub async fn extract_pdf_supervised_with_timeout(
    pdf_bytes: &[u8],
    options: &ExtractOptions,
    worker_executable: Option<&Path>,
    timeout: Duration,
) -> std::result::Result<PdfExtractionResult, PdfWorkerError> {
    extract_pdf_worker(
        pdf_bytes,
        options,
        worker_executable,
        timeout,
        MAX_PDF_WORKER_RSS_BYTES,
        &super::ProjectionContext::default(),
    )
    .await
}

pub async fn extract_pdf_supervised_with_limits(
    pdf_bytes: &[u8],
    options: &ExtractOptions,
    worker_executable: Option<&Path>,
    timeout: Duration,
    max_rss_bytes: u64,
) -> std::result::Result<PdfExtractionResult, PdfWorkerError> {
    extract_pdf_worker(
        pdf_bytes,
        options,
        worker_executable,
        timeout,
        max_rss_bytes,
        &super::ProjectionContext::default(),
    )
    .await
}

/// Samples resident memory (RSS) in bytes for `pid` on macOS and Linux.
pub(crate) fn sample_process_rss_bytes(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let ret = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast::<libc::c_void>(),
                size,
            )
        };
        (ret == size).then_some(info.pti_resident_size)
    }
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size = u64::try_from(page_size).ok()?;
        resident_pages.checked_mul(page_size)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

async fn extract_pdf_worker(
    pdf_bytes: &[u8],
    options: &ExtractOptions,
    worker_executable: Option<&Path>,
    timeout: Duration,
    max_rss_bytes: u64,
    proj_ctx: &super::ProjectionContext,
) -> std::result::Result<PdfExtractionResult, PdfWorkerError> {
    let worker_format = match options.format {
        OutputFormat::Markdown => PdfWorkerFormat::Markdown,
        OutputFormat::Text | OutputFormat::Html => PdfWorkerFormat::Text,
    };
    let req_header = PdfWorkerRequestHeader {
        format: worker_format,
        max_pages: MAX_PDF_PAGES,
        max_text_bytes: MAX_PDF_TEXT_BYTES,
        strip_concealed_unicode: super::strips_concealed_unicode(options),
    };
    let resp = supervised_pdf_response(
        pdf_bytes,
        req_header,
        worker_executable,
        timeout,
        max_rss_bytes,
    )
    .await?;
    finalize_pdf_worker_response(resp, options, proj_ctx)
}

async fn admit_worker(
    semaphore: Arc<Semaphore>,
    deadline: tokio::time::Instant,
) -> std::result::Result<tokio::sync::OwnedSemaphorePermit, PdfWorkerError> {
    tokio::time::timeout_at(deadline, semaphore.acquire_owned())
        .await
        .map_err(|_| PdfWorkerError::Timeout)?
        .map_err(|_| PdfWorkerError::WorkerFailed)
}

async fn supervised_pdf_response(
    pdf_bytes: &[u8],
    req_header: PdfWorkerRequestHeader,
    worker_executable: Option<&Path>,
    timeout: Duration,
    max_rss_bytes: u64,
) -> std::result::Result<PdfWorkerResponse, PdfWorkerError> {
    if pdf_bytes.len() > DEFAULT_PDF_MAX_RESPONSE_BYTES {
        return Err(PdfWorkerError::ParseError);
    }
    let deadline = tokio::time::Instant::now()
        .checked_add(timeout)
        .ok_or(PdfWorkerError::Timeout)?;
    let exe = resolve_pdf_worker_executable(worker_executable)
        .map_err(|_| PdfWorkerError::WorkerFailed)?;
    let permit = admit_worker(worker_semaphore().clone(), deadline).await?;
    let probe = req_header.format == PdfWorkerFormat::ProbeSandbox;
    let header_bytes = serde_json::to_vec(&req_header).map_err(|_| PdfWorkerError::WorkerFailed)?;
    let header_len = u32::try_from(header_bytes.len()).map_err(|_| PdfWorkerError::WorkerFailed)?;
    let pdf_len = u32::try_from(pdf_bytes.len()).map_err(|_| PdfWorkerError::ParseError)?;

    let mut cmd = Command::new(&exe);
    cmd.env_clear();
    for key in WORKER_ENV_ALLOWLIST {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.arg("--internal-pdf-extract")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if tokio::time::Instant::now() >= deadline {
        return Err(PdfWorkerError::Timeout);
    }
    let mut child = cmd.spawn().map_err(|_| PdfWorkerError::WorkerFailed)?;
    let stdin = child.stdin.take();

    // A dedicated supervisor task owns BOTH the child handle and the concurrency permit
    // through kill + reap, so caller cancellation cannot release semaphore capacity
    // before the child OS process terminates and is reaped.
    // Nothing awaits between the spawn above and this task.
    let (mut res_tx, mut res_rx) =
        tokio::sync::oneshot::channel::<std::result::Result<PdfWorkerResponse, PdfWorkerError>>();
    tokio::spawn(async move {
        let _permit = permit;
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let _ = res_tx.send(Err(PdfWorkerError::WorkerFailed));
            return;
        };

        let run_worker = async {
            let read_fut = async {
                let mut len_buf = [0u8; 4];
                stdout.read_exact(&mut len_buf).await?;
                let meta_len = u32::from_be_bytes(len_buf) as usize;
                if meta_len == 0 || meta_len > MAX_WORKER_META_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "PDF worker metadata frame exceeded bounds",
                    ));
                }
                let mut meta_buf = vec![0u8; meta_len];
                stdout.read_exact(&mut meta_buf).await?;

                stdout.read_exact(&mut len_buf).await?;
                let body_len = u32::from_be_bytes(len_buf) as usize;
                if body_len > MAX_PDF_TEXT_BYTES || (probe && body_len != 0) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "PDF worker content frame exceeded bounds",
                    ));
                }
                let mut body_buf = vec![0u8; body_len];
                if body_len > 0 {
                    stdout.read_exact(&mut body_buf).await?;
                }
                Ok::<(Vec<u8>, Vec<u8>), std::io::Error>((meta_buf, body_buf))
            };

            let (meta_buf, body_buf) = read_fut.await.map_err(|_| PdfWorkerError::WorkerFailed)?;
            let meta: PdfWorkerResponseMeta =
                serde_json::from_slice(&meta_buf).map_err(|_| PdfWorkerError::WorkerFailed)?;
            let content = String::from_utf8(body_buf).map_err(|_| PdfWorkerError::WorkerFailed)?;
            Ok(PdfWorkerResponse { meta, content })
        };

        let child_pid = child.id();
        let rss_watchdog = async {
            if max_rss_bytes == 0 {
                std::future::pending::<()>().await;
            }
            let mut ticker = tokio::time::interval(PDF_WATCHDOG_POLL_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if let Some(pid) = child_pid {
                    if sample_process_rss_bytes(pid).is_some_and(|rss| rss > max_rss_bytes) {
                        break;
                    }
                }
            }
        };

        let outcome = tokio::select! {
            biased;
            _ = res_tx.closed() => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return;
            }
            _ = rss_watchdog => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                Err(PdfWorkerError::WorkerFailed)
            }
            res = tokio::time::timeout_at(deadline, async {
                let resp = run_worker.await?;
                let status = child.wait().await.map_err(|_| PdfWorkerError::WorkerFailed)?;
                if !status.success() || (!probe && resp.meta.sandbox_probe) || (probe && resp.meta.layout.is_some()) {
                    return Err(PdfWorkerError::WorkerFailed);
                }
                if !resp.meta.ok {
                    return Err(resp.meta.error.unwrap_or(PdfWorkerError::WorkerFailed));
                }
                if resp.meta.error.is_some() {
                    return Err(PdfWorkerError::WorkerFailed);
                }
                Ok(resp)
            }) => {
                match res {
                    Ok(inner) => inner,
                    Err(_) => {
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        Err(PdfWorkerError::Timeout)
                    }
                }
            }
        };

        // Ensure child is always reaped on error paths before releasing `_permit`.
        if outcome.is_err() && child.try_wait().ok().flatten().is_none() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        let _ = res_tx.send(outcome);
    });

    // The caller's own buffer feeds the worker, so a large PDF is never copied. If the caller is
    // cancelled, `stdin` closes and the supervisor kills the worker.
    let feed = async move {
        if let Some(mut stdin) = stdin {
            stdin.write_all(&header_len.to_be_bytes()).await?;
            stdin.write_all(&header_bytes).await?;
            stdin.write_all(&pdf_len.to_be_bytes()).await?;
            stdin.write_all(pdf_bytes).await?;
        }
        Ok::<(), std::io::Error>(())
    };
    // A failed write needs no handling of its own: the worker then reports an error or exits.
    let outcome = tokio::select! {
        biased;
        outcome = &mut res_rx => outcome,
        _ = feed => res_rx.await,
    };
    outcome.map_err(|_| PdfWorkerError::WorkerFailed)?
}

fn apply_pdf_fragment(
    draft: &mut super::ExtractedDocumentDraft,
    options: &ExtractOptions,
    page_starts: &[(usize, usize)],
    page_count: usize,
    inspected_pages: usize,
    truncated: bool,
) {
    if !options.fragment_window_eligible() {
        return;
    }
    match options.fragment.as_ref() {
        Some(super::FragmentTarget::PdfPage(page_num)) => {
            let page_idx_1 = *page_num as usize;
            if let Some(&(_, start_offset)) = page_starts.iter().find(|&&(p, _)| p == page_idx_1) {
                draft.resolved_fragment = Some(super::fragment::ResolvedFragment {
                    label: format!("page={page_num}"),
                    start_offset,
                    allow_heading_context: false,
                });
            } else if page_count > 0 && page_idx_1 > page_count {
                draft.fragment_miss_warning = Some(format!(
                    "Requested PDF page {page_num} is out of range (document has {page_count} pages); returning document from start."
                ));
            } else if page_idx_1 > inspected_pages
                || (truncated
                    && page_starts
                        .last()
                        .is_none_or(|&(last, _)| page_idx_1 > last))
            {
                draft.fragment_miss_warning = Some(format!(
                    "Requested PDF page {page_num} is beyond the PDF extraction cap; returning document from start."
                ));
            } else {
                draft.fragment_miss_warning = Some(format!(
                    "Requested PDF page {page_num} has no extractable text (scanned or blank page); returning document from start."
                ));
            }
        }
        Some(_) => {
            draft.fragment_miss_warning =
                Some(super::fragment::FRAGMENT_NOT_FOUND_WARNING.to_string());
        }
        None if options.fragment_rejected => {
            draft.fragment_miss_warning =
                Some(super::fragment::FRAGMENT_NOT_FOUND_WARNING.to_string());
        }
        None => {}
    }
}

/// The worker limits, normalization, text identity and heading scans are
/// independent of the display cap. Only the final Markdown slice and advice
/// for the visible range change. Keep worker warnings and source truncation.
pub(crate) fn cap_canonical_document(doc: &mut ExtractedDocument, options: &ExtractOptions) {
    debug_assert!(!options.has_selection_or_offset());
    if options.max_bytes.is_none_or(|cap| doc.content.len() <= cap) {
        return;
    }
    // A canonical PDF has only PdfWarningKind::message and optional final
    // table advice. Undo that exact append before fitting warnings for the
    // slice. No document text or upstream diagnostic enters this field.
    if let Some(warning) = &mut doc.warning {
        let advice = super::structure::TABLE_ADVISORY;
        if warning == advice {
            doc.warning = None;
        } else if let Some(base) = warning
            .strip_suffix(advice)
            .and_then(|s| s.strip_suffix(ExtractedDocument::ADVICE_SEPARATOR))
        {
            warning.truncate(base.len());
        }
    }
    let projection = super::apply_projection_or_slice(&doc.content, options);
    super::apply_document_projection(doc, projection);
    doc.advise_tables(options, None);
}

/// Re-project an already-extracted unprojected PDF [`PdfExtractionResult`] with caller
/// projection options (used by request-local multi-anchor search-read grouping).
pub(crate) fn project_pdf_from_result(
    base: &PdfExtractionResult,
    options: &ExtractOptions,
    proj_ctx: &super::ProjectionContext,
) -> ExtractedDocument {
    let mut draft = super::ExtractedDocumentDraft::from(base.document.clone());
    if !base.page_starts.is_empty() {
        draft.selection = super::AppliedSelection::PdfPages;
    }
    let inspected_pages = base
        .page_starts
        .last()
        .map_or(base.page_count, |&(last, _)| last.max(base.page_count));
    apply_pdf_fragment(
        &mut draft,
        options,
        &base.page_starts,
        base.page_count,
        if matches!(base.warning_kind, Some(PdfWarningKind::PageCapExceeded)) {
            base.page_starts.last().map_or(0, |&(last, _)| last)
        } else {
            inspected_pages
        },
        base.document.truncated,
    );
    let effective_ctx = super::ProjectionContext::acquired(
        proj_ctx.acquisition_complete && base.content_outcome == ContentOutcome::Complete,
        proj_ctx.acquisition_digest.clone(),
        proj_ctx.authenticated,
        false,
    );
    draft.finish(options, &effective_ctx)
}

fn finalize_pdf_worker_response(
    resp: PdfWorkerResponse,
    options: &ExtractOptions,
    proj_ctx: &super::ProjectionContext,
) -> std::result::Result<PdfExtractionResult, PdfWorkerError> {
    let page_starts = resp.meta.page_starts;
    let document_tail_start = resp.meta.document_tail_start;
    let content_outcome = resp.meta.outcome.unwrap_or(ContentOutcome::Complete);
    let structure = match resp.meta.layout {
        Some(layout) if options.format == OutputFormat::Markdown => Some(
            layout
                .resolve(&resp.content, &page_starts, document_tail_start)
                .ok_or(PdfWorkerError::WorkerFailed)?,
        ),
        Some(_) => return Err(PdfWorkerError::WorkerFailed),
        None => None,
    };
    let raw_content = if options.format == OutputFormat::Html {
        let escaped = quick_xml::escape::partial_escape(&resp.content);
        format!("<article><pre>{escaped}</pre></article>")
    } else {
        resp.content
    };

    let mut raw_doc = ExtractedDocument::plain(resp.meta.title, raw_content, resp.meta.truncated)
        .with_warning(
            resp.meta
                .warning_kind
                .map(|w| w.message(resp.meta.inspected_pages, resp.meta.page_count)),
        );
    raw_doc.structure = structure;
    raw_doc.mark_incomplete_if(
        resp.meta.has_incomplete_pages,
        super::CompletenessFlags::SCANNED_PDF_PAGES,
    );
    let mut draft = super::ExtractedDocumentDraft::from(raw_doc);
    if !page_starts.is_empty() {
        draft.selection = super::AppliedSelection::PdfPages;
    }
    apply_pdf_fragment(
        &mut draft,
        options,
        &page_starts,
        resp.meta.page_count,
        resp.meta.inspected_pages,
        resp.meta.truncated,
    );
    let effective_ctx = super::ProjectionContext::acquired(
        proj_ctx.acquisition_complete && content_outcome == ContentOutcome::Complete,
        proj_ctx.acquisition_digest.clone(),
        proj_ctx.authenticated,
        false,
    );
    let doc = draft.finish(options, &effective_ctx);

    Ok(PdfExtractionResult {
        document: doc,
        content_outcome,
        warning_kind: resp.meta.warning_kind,
        page_count: resp.meta.page_count,
        page_starts,
        document_tail_start,
        sandbox_posture: resp.meta.sandbox_posture,
    })
}

/// Entry point for the hidden `pleb --internal-pdf-extract` child worker.
pub fn run_pdf_worker_stdio() -> i32 {
    apply_worker_rlimits();

    let mut resp = match read_worker_request() {
        Ok((req, pdf_bytes)) => match apply_worker_post_stdin_sandbox() {
            Ok(posture) if req.format == PdfWorkerFormat::ProbeSandbox => PdfWorkerResponse {
                meta: PdfWorkerResponseMeta {
                    ok: true,
                    sandbox_probe: true,
                    sandbox_posture: Some(posture),
                    ..Default::default()
                },
                content: String::new(),
            },
            Ok(posture) => {
                let mut resp = extract_pdf_in_worker(&req, pdf_bytes);
                resp.meta.sandbox_posture = Some(posture);
                resp
            }
            Err(_) => error_response(PdfWorkerError::WorkerFailed),
        },
        Err(err) => error_response(err),
    };

    if write_worker_response(&mut resp).is_ok() {
        0
    } else {
        1
    }
}

/// Fuzz/regression entry point exercising the in-process PDF parser with strict bounds and
/// semantic invariants (encrypted fail-closed, output byte cap, inspected page cap, zero
/// concealed Unicode).
#[doc(hidden)]
pub fn fuzz_parse_pdf_bytes(bytes: &[u8]) {
    if bytes.is_empty() || bytes.len() > 2 * 1024 * 1024 {
        return;
    }
    let req = PdfWorkerRequestHeader {
        format: PdfWorkerFormat::Markdown,
        max_pages: 16,
        max_text_bytes: 256 * 1024,
        strip_concealed_unicode: true,
    };
    let mut resp = extract_pdf_in_worker(&req, bytes.to_vec());

    // 1. Output size never exceeds max_text_bytes.
    assert!(
        resp.content.len() <= req.max_text_bytes,
        "PDF worker output ({} B) exceeded max_text_bytes ({} B)",
        resp.content.len(),
        req.max_text_bytes
    );

    // 2. Inspected pages (not total `page_count`) and emitted page markers never exceed max_pages.
    assert!(
        resp.meta.inspected_pages <= req.max_pages,
        "PDF worker inspected_pages ({}) exceeded max_pages ({})",
        resp.meta.inspected_pages,
        req.max_pages
    );
    assert!(
        resp.meta.page_starts.len() <= req.max_pages,
        "PDF worker emitted {} page_starts exceeding max_pages ({})",
        resp.meta.page_starts.len(),
        req.max_pages
    );
    for &(page_num, start) in &resp.meta.page_starts {
        assert!(
            (1..=req.max_pages).contains(&page_num),
            "PDF worker page_start page {page_num} outside 1..={}",
            req.max_pages
        );
        assert!(
            start < resp.content.len() && resp.content.is_char_boundary(start),
            "PDF worker page_start offset {start} invalid for content len {}",
            resp.content.len()
        );
    }
    if let Some(tail_start) = resp.meta.document_tail_start {
        assert!(
            tail_start < resp.content.len() && resp.content.is_char_boundary(tail_start),
            "PDF worker document_tail_start offset {tail_start} invalid for content len {}",
            resp.content.len()
        );
        if let Some(&(_, last_page_start)) = resp.meta.page_starts.last() {
            assert!(
                tail_start > last_page_start,
                "PDF worker document_tail_start {tail_start} must follow last page start {last_page_start}"
            );
        }
    }

    if let Some(layout) = resp.meta.layout.take() {
        assert!(
            layout
                .resolve(
                    &resp.content,
                    &resp.meta.page_starts,
                    resp.meta.document_tail_start
                )
                .is_some(),
            "PDF worker geometry or retrieval offsets did not validate"
        );
    }

    // 3. Zero concealed Unicode in emitted content or title when stripping is enabled.
    if req.strip_concealed_unicode {
        assert!(
            !resp.content.chars().any(super::is_concealed_unicode),
            "PDF worker leaked concealed Unicode in content"
        );
        if let Some(title) = resp.meta.title.as_deref() {
            assert!(
                !title.chars().any(super::is_concealed_unicode),
                "PDF worker leaked concealed Unicode in title"
            );
        }
    }

    // 4. PDFs that need a password must fail closed with `PdfWorkerError::Encrypted` and empty content.
    // Asked of the bytes the worker parses, which end in the repair marker.
    let parsed_bytes = [bytes, super::pdf_engine::REPAIR_MARKER].concat();
    if matches!(
        hayro_syntax::Pdf::new(Arc::new(parsed_bytes)),
        Err(hayro_syntax::LoadPdfError::Decryption(_))
    ) {
        assert!(
            !resp.meta.ok
                && resp.meta.error == Some(PdfWorkerError::Encrypted)
                && resp.content.is_empty(),
            "password-protected PDF must fail closed with PdfWorkerError::Encrypted, got {:?}",
            resp.meta
        );
    }
    if !resp.meta.ok {
        assert!(
            resp.meta.error.is_some() && resp.content.is_empty(),
            "failed PDF response must include error and empty content: {:?}",
            resp.meta
        );
    }
}

fn read_worker_request() -> std::result::Result<(PdfWorkerRequestHeader, Vec<u8>), PdfWorkerError> {
    let mut stdin = std::io::stdin().lock();
    let mut len_buf = [0u8; 4];
    stdin
        .read_exact(&mut len_buf)
        .map_err(|_| PdfWorkerError::WorkerFailed)?;
    let header_len = u32::from_be_bytes(len_buf) as usize;
    if header_len == 0 || header_len > MAX_WORKER_HEADER_BYTES {
        return Err(PdfWorkerError::WorkerFailed);
    }
    let mut header_buf = vec![0u8; header_len];
    stdin
        .read_exact(&mut header_buf)
        .map_err(|_| PdfWorkerError::WorkerFailed)?;
    let req: PdfWorkerRequestHeader =
        serde_json::from_slice(&header_buf).map_err(|_| PdfWorkerError::WorkerFailed)?;

    stdin
        .read_exact(&mut len_buf)
        .map_err(|_| PdfWorkerError::ParseError)?;
    let pdf_len = u32::from_be_bytes(len_buf) as usize;
    // Diagnostics use the same post-stdin setup as extraction, with no document to parse.
    if (pdf_len == 0) != (req.format == PdfWorkerFormat::ProbeSandbox)
        || pdf_len > DEFAULT_PDF_MAX_RESPONSE_BYTES
    {
        return Err(PdfWorkerError::ParseError);
    }
    // Leave room for the marker, so that opening the document does not copy it.
    let mut pdf_bytes = Vec::with_capacity(pdf_len + super::pdf_engine::REPAIR_MARKER.len());
    pdf_bytes.resize(pdf_len, 0);
    stdin
        .read_exact(&mut pdf_bytes)
        .map_err(|_| PdfWorkerError::ParseError)?;

    Ok((req, pdf_bytes))
}

fn error_response(err: PdfWorkerError) -> PdfWorkerResponse {
    PdfWorkerResponse {
        meta: PdfWorkerResponseMeta {
            error: Some(err),
            ..Default::default()
        },
        content: String::new(),
    }
}

fn write_worker_response(resp: &mut PdfWorkerResponse) -> Result<()> {
    let mut encoded_meta = serde_json::to_vec(&resp.meta)?;
    // An exceptionally long escaped title or page index can leave less
    // metadata room than usual. Keep text intact and signal the omitted index.
    if encoded_meta.len() > MAX_WORKER_META_BYTES && resp.meta.layout.is_some() {
        let mut omitted = structure::Layout::default();
        omitted.partial = true;
        resp.meta.layout = Some(omitted);
        encoded_meta = serde_json::to_vec(&resp.meta)?;
    }
    if encoded_meta.len() > MAX_WORKER_META_BYTES {
        bail!("PDF worker metadata exceeded its frame budget");
    }
    let meta_len = u32::try_from(encoded_meta.len())?;
    let content_bytes = resp.content.as_bytes();
    let content_len = u32::try_from(content_bytes.len())?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&meta_len.to_be_bytes())?;
    stdout.write_all(&encoded_meta)?;
    stdout.write_all(&content_len.to_be_bytes())?;
    stdout.write_all(content_bytes)?;
    stdout.flush()?;
    Ok(())
}

fn sanitize_outline_title(raw: &str) -> std::borrow::Cow<'_, str> {
    let expanded = super::pdf_engine::expand_ligatures_cow(super::sanitize_single_line_text(
        raw,
        super::BareControlMode::Space,
    ));
    match expanded.char_indices().nth(120) {
        Some((byte_idx, _)) => {
            let mut out = expanded[..byte_idx].trim_end().to_owned();
            out.push('…');
            std::borrow::Cow::Owned(out)
        }
        None => expanded,
    }
}

fn render_outline_items(
    items: &[super::pdf_engine::OutlineNode],
    depth: usize,
    is_md: bool,
    emitted: &mut usize,
    out: &mut String,
) {
    if depth >= MAX_OUTLINE_DEPTH {
        return;
    }
    for item in items {
        if *emitted >= MAX_OUTLINE_ITEMS {
            return;
        }
        let title = sanitize_outline_title(&item.title);
        if !title.is_empty() {
            let indent = "  ".repeat(depth);
            let page_suffix = match item.page_index {
                Some(idx) => format!(" (Page {})", idx + 1),
                None => String::new(),
            };
            let rendered_title = if is_md {
                super::escape_md_link_brackets(&title)
            } else {
                title
            };
            out.push_str(&format!("{indent}- {rendered_title}{page_suffix}\n"));
            *emitted += 1;
        }
        if !item.children.is_empty() {
            render_outline_items(&item.children, depth + 1, is_md, emitted, out);
        }
    }
}

fn format_pdf_extras_block(
    annotations: &[super::pdf_engine::PdfAnnotationEntry],
    form_fields: &[super::pdf_engine::PdfFormFieldEntry],
    is_md: bool,
    orphan_section: bool,
    strip_concealed: bool,
) -> String {
    let mut buf = String::new();
    let sanitize = |raw: &str| {
        let mut s = raw.to_string();
        if strip_concealed {
            super::strip_concealed_unicode(&mut s);
        }
        let s = super::sanitize_terminal_text(&s);
        let collapsed: Vec<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        let joined = collapsed.join(" ");
        if is_md {
            let escaped = super::escape_md_link_brackets(&joined);
            if escaped.starts_with('#') {
                format!("\\{escaped}")
            } else {
                escaped.into_owned()
            }
        } else {
            joined
        }
    };

    if !annotations.is_empty() {
        let mut lines = Vec::new();
        for annot in annotations {
            let text = sanitize(&annot.text);
            if text.is_empty() {
                continue;
            }
            let author = annot
                .author
                .as_deref()
                .map(sanitize)
                .filter(|a| !a.is_empty());
            match author {
                Some(author) => lines.push(format!("- [{author}] {text}")),
                None => lines.push(format!("- {text}")),
            }
        }
        if !lines.is_empty() {
            let heading = if is_md {
                "### Annotations\n\n"
            } else {
                "[Annotations]\n"
            };
            buf.push_str(heading);
            buf.push_str(&lines.join("\n"));
        }
    }

    if !form_fields.is_empty() {
        let mut lines = Vec::new();
        for field in form_fields {
            let val = sanitize(&field.value);
            if val.is_empty() {
                continue;
            }
            let name = sanitize(&field.name);
            if name.is_empty() {
                lines.push(format!("- {val}"));
            } else if is_md {
                lines.push(format!("- **{name}:** {val}"));
            } else {
                lines.push(format!("- {name}: {val}"));
            }
        }
        if !lines.is_empty() {
            if !buf.is_empty() {
                buf.push_str("\n\n");
            }
            let heading = match (is_md, orphan_section) {
                (true, true) => "## Form Fields\n\n",
                (true, false) => "### Form Fields\n\n",
                (false, _) => "[Form Fields]\n",
            };
            buf.push_str(heading);
            buf.push_str(&lines.join("\n"));
        }
    }

    buf
}

fn extract_pdf_in_worker(req: &PdfWorkerRequestHeader, pdf_bytes: Vec<u8>) -> PdfWorkerResponse {
    let doc = match super::pdf_engine::ReadOnlyPdf::from_bytes(pdf_bytes) {
        Ok(d) => d,
        Err(super::pdf_engine::PdfOpenError::Encrypted) => {
            return error_response(PdfWorkerError::Encrypted);
        }
        Err(super::pdf_engine::PdfOpenError::ParseError) => {
            return error_response(PdfWorkerError::ParseError);
        }
    };

    let page_count = doc.page_count();
    let mut title = doc.metadata_title();

    let max_pages = req.max_pages.min(MAX_PDF_PAGES);
    let max_text_bytes = req.max_text_bytes.min(MAX_PDF_TEXT_BYTES);
    let pages_to_inspect = doc.pages_within_budget(max_pages);
    let is_md = req.format == PdfWorkerFormat::Markdown;

    let mut out = String::new();
    let mut truncated = false;
    let mut warning_kind: Option<PdfWarningKind> = None;

    if let Some(outline) = doc.extract_outline(MAX_OUTLINE_DEPTH, MAX_OUTLINE_ITEMS) {
        let mut outline_buf = String::new();
        let mut emitted = 0usize;
        render_outline_items(&outline, 0, is_md, &mut emitted, &mut outline_buf);
        if req.strip_concealed_unicode {
            super::strip_concealed_unicode(&mut outline_buf);
        }
        if emitted > 0 {
            let section = if is_md {
                format!("## Contents\n\n{}\n", outline_buf.trim_end())
            } else {
                format!("[Contents]\n{}\n\n", outline_buf.trim_end())
            };
            if section.len() < max_text_bytes {
                out.push_str(&section);
                if is_md {
                    out.push('\n');
                }
            }
        }
    }

    let mut extracted_text_chars = 0usize;
    let mut failed_pages = 0usize;
    let mut has_unextracted_image_page = false;
    let mut has_suppressed_invisible_text = false;
    let mut has_incomplete_pages = false;
    let mut page_starts = Vec::new();
    let mut layout = structure::Layout::default();
    let mut document_tail_start = None;

    let extras = doc.extract_document_extras(pages_to_inspect);
    let has_unresolved_annotations = extras.has_unresolved_annotations;

    let mut inspected_pages = 0usize;
    doc.learn_margins(pages_to_inspect);
    for page_idx in 0..pages_to_inspect {
        inspected_pages += 1;
        let mut marks = super::pdf_engine::PageMarks::default();
        let (page_text, heading, suppressed_invisible, page_incomplete) =
            match doc.extract_page_with_marks(page_idx, is_md, &mut marks) {
                Ok(text) => text,
                Err(()) => {
                    failed_pages += 1;
                    if page_count <= 1 {
                        return error_response(PdfWorkerError::ParseError);
                    }
                    continue;
                }
            };
        has_suppressed_invisible_text = has_suppressed_invisible_text || suppressed_invisible;
        has_incomplete_pages = has_incomplete_pages || page_incomplete;
        title = title.or(heading);
        let clean_text = if req.strip_concealed_unicode {
            super::strip_concealed_unicode_cow(&page_text)
        } else {
            std::borrow::Cow::Borrowed(page_text.as_str())
        };
        let page_extras_text = extras
            .per_page
            .get(&page_idx)
            .map(|pe| {
                format_pdf_extras_block(
                    &pe.annotations,
                    &pe.form_fields,
                    is_md,
                    false,
                    req.strip_concealed_unicode,
                )
            })
            .unwrap_or_default();
        let trimmed = clean_text.trim();
        let non_ws = trimmed.chars().filter(|ch| !ch.is_whitespace()).count()
            + page_extras_text
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .count();
        // A native layer does not cover images or unresolved/appearance-only annotations.
        has_unextracted_image_page = has_unextracted_image_page || doc.page_has_images(page_idx);
        if non_ws == 0 {
            continue;
        }
        extracted_text_chars = extracted_text_chars.saturating_add(non_ws);

        let mut formatted_body = if trimmed.is_empty() {
            String::new()
        } else if is_md {
            demote_nested_headings(trimmed)
        } else {
            trimmed.to_string()
        };
        if is_md {
            let base = out.len() + format!("## Page {}\n\n", page_idx + 1).len();
            if page_incomplete || base.saturating_add(formatted_body.len()) > max_text_bytes {
                layout.withhold_page(&marks);
            } else {
                layout.page(page_idx + 1, base, &page_text, &formatted_body, marks);
            }
        }
        if !page_extras_text.is_empty() {
            if !formatted_body.is_empty() {
                formatted_body.push_str("\n\n");
            }
            formatted_body.push_str(&page_extras_text);
        }
        let page_block = if is_md {
            format!("## Page {}\n\n{}\n\n", page_idx + 1, formatted_body)
        } else {
            format!("[Page {}]\n{}\n\n", page_idx + 1, formatted_body)
        };

        let remaining = max_text_bytes.saturating_sub(out.len());
        if is_md && page_block.find('\n').is_some_and(|end| end < remaining) {
            page_starts.push((page_idx + 1, out.len()));
        }
        if out.len().saturating_add(page_block.len()) > max_text_bytes {
            let rem = max_text_bytes.saturating_sub(out.len());
            if rem > 0 {
                let cut = floor_char_boundary(&page_block, rem);
                out.push_str(&page_block[..cut]);
            }
            truncated = true;
            warning_kind = Some(PdfWarningKind::OutputTruncated);
            break;
        }
        out.push_str(&page_block);
    }

    if !truncated && !extras.orphan_form_fields.is_empty() {
        let orphan_text = format_pdf_extras_block(
            &[],
            &extras.orphan_form_fields,
            is_md,
            true,
            req.strip_concealed_unicode,
        );
        if !orphan_text.is_empty() {
            let orphan_non_ws = orphan_text.chars().filter(|ch| !ch.is_whitespace()).count();
            extracted_text_chars = extracted_text_chars.saturating_add(orphan_non_ws);
            let block = format!("{orphan_text}\n\n");
            let remaining = max_text_bytes.saturating_sub(out.len());
            if is_md && block.find('\n').is_some_and(|end| end < remaining) {
                document_tail_start = Some(out.len());
            }
            if out.len().saturating_add(block.len()) > max_text_bytes {
                let rem = max_text_bytes.saturating_sub(out.len());
                if rem > 0 {
                    let cut = floor_char_boundary(&block, rem);
                    out.push_str(&block[..cut]);
                }
                truncated = true;
                warning_kind = Some(PdfWarningKind::OutputTruncated);
            } else {
                out.push_str(&block);
            }
        }
    }

    if extracted_text_chars == 0 && failed_pages > 0 {
        return error_response(PdfWorkerError::ParseError);
    }

    let all_pages_inspected = pages_to_inspect == page_count && !truncated && failed_pages == 0;
    let outcome = if extracted_text_chars > 0 {
        if warning_kind.is_none() && page_count > pages_to_inspect {
            truncated = true;
            warning_kind = Some(PdfWarningKind::PageCapExceeded);
        } else if warning_kind.is_none() && failed_pages > 0 {
            warning_kind = Some(PdfWarningKind::PartialPageErrors);
        } else if warning_kind.is_none() && has_suppressed_invisible_text {
            warning_kind = Some(PdfWarningKind::InvisibleTextSuppressed);
        }
        ContentOutcome::Complete
    } else if all_pages_inspected {
        if has_unextracted_image_page {
            warning_kind = Some(PdfWarningKind::ImageOnly);
            ContentOutcome::ImageOnlyDocument
        } else if has_suppressed_invisible_text {
            warning_kind = Some(PdfWarningKind::InvisibleTextSuppressed);
            ContentOutcome::IncompleteShell
        } else {
            warning_kind = Some(PdfWarningKind::NoExtractableText);
            ContentOutcome::IncompleteShell
        }
    } else {
        if page_count > pages_to_inspect {
            truncated = true;
            warning_kind = Some(PdfWarningKind::PageCapExceeded);
        } else {
            warning_kind = Some(PdfWarningKind::NoExtractableText);
        }
        ContentOutcome::IncompleteShell
    };

    if req.strip_concealed_unicode {
        if let Some(title) = title.as_mut() {
            super::strip_concealed_unicode(title);
        }
    }
    out.truncate(out.trim_end().len());
    let content = out;
    page_starts.retain(|&(_, start)| start < content.len());
    document_tail_start = document_tail_start.filter(|&start| start < content.len());
    layout.partial |= truncated
        || failed_pages > 0
        || has_incomplete_pages
        || has_unextracted_image_page
        || has_suppressed_invisible_text
        || has_unresolved_annotations;
    PdfWorkerResponse {
        meta: PdfWorkerResponseMeta {
            title: title.filter(|s| !s.trim().is_empty()),
            ok: true,
            error: None,
            page_count,
            inspected_pages,
            extracted_text_chars,
            truncated,
            has_incomplete_pages: failed_pages > 0
                || has_unextracted_image_page
                || has_unresolved_annotations
                || has_suppressed_invisible_text
                || has_incomplete_pages,
            outcome: Some(outcome),
            warning_kind,
            page_starts,
            document_tail_start,
            layout: is_md.then_some(layout),
            sandbox_probe: false,
            sandbox_posture: None,
        },
        content,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn admission_timeout_does_not_consume_worker_capacity() {
        let semaphore = Arc::new(Semaphore::new(1));
        let held = semaphore.clone().acquire_owned().await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        assert_eq!(
            admit_worker(semaphore.clone(), deadline).await.unwrap_err(),
            PdfWorkerError::Timeout
        );
        drop(held);
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[test]
    fn outline_ligatures_count_toward_limit() {
        assert_eq!(
            sanitize_outline_title(&"ﬃ".repeat(41)),
            format!("{}…", "ffi".repeat(40))
        );
    }

    #[test]
    fn outline_title_strips_terminal_escapes_before_control_normalization() {
        assert_eq!(
            sanitize_outline_title(
                "\x1b[31mChapter 1\x1b[0m \x1b]52;c;ZGF0YQ==\x07\u{009B}32mIntro\u{009B}0m \u{009D}0;spoof\u{009C}Literal [31m"
            ),
            "Chapter 1 Intro Literal [31m"
        );
        // Bare C0/C1 controls (e.g. form-feed `\x0c`, vertical tab `\x0b`, `\r`, `\n`, `\t`)
        // collapse to single spaces rather than gluing adjacent words together.
        assert_eq!(sanitize_outline_title("Chapter\u{000C}One"), "Chapter One");
        assert_eq!(
            sanitize_outline_title("Chapter\u{000C}\u{000B}  \t\nOne\r\nTwo"),
            "Chapter One Two"
        );
    }

    #[test]
    fn pdf_incomplete_pages_and_image_only_never_certify_absence() {
        let find_opts = ExtractOptions {
            find: Some("missing_clause".into()),
            ..Default::default()
        };
        let focus_opts = ExtractOptions {
            focus: Some("Page missing_clause".into()),
            ..Default::default()
        };

        // 1. Image-only PDF (`ContentOutcome::ImageOnlyDocument`) must never certify absence.
        let image_only_resp = PdfWorkerResponse {
            meta: PdfWorkerResponseMeta {
                title: Some("Scanned".into()),
                ok: true,
                error: None,
                page_count: 1,
                inspected_pages: 1,
                extracted_text_chars: 0,
                truncated: false,
                has_incomplete_pages: true,
                outcome: Some(ContentOutcome::ImageOnlyDocument),
                warning_kind: Some(PdfWarningKind::ImageOnly),
                page_starts: Vec::new(),
                document_tail_start: None,
                layout: None,
                sandbox_probe: false,
                sandbox_posture: None,
            },
            content: String::new(),
        };
        let image_only = finalize_pdf_worker_response(
            image_only_resp,
            &find_opts,
            &crate::extract::ProjectionContext::default(),
        )
        .unwrap();
        assert_eq!(
            image_only.content_outcome,
            ContentOutcome::ImageOnlyDocument
        );
        assert!(image_only.document.is_source_incomplete());
        assert!(image_only
            .document
            .completeness
            .contains(crate::extract::CompletenessFlags::SCANNED_PDF_PAGES));
        let fr = image_only.document.find_result.as_ref().unwrap();
        assert!(!fr.complete && !fr.certified_absent);
        assert!(image_only
            .document
            .content
            .contains("absence not certified"));

        // 2. Mixed PDF (Page 1 text + Page 2 scanned image or decode failure) sets
        //    `has_incomplete_pages = true` -> `source_incomplete = true`, blocking both
        //    `certified_absent` on `--find` and `"absent from entire extracted document"` on `--focus`.
        let mixed_find = finalize_pdf_worker_response(
            PdfWorkerResponse {
                meta: PdfWorkerResponseMeta {
                    title: Some("Mixed".into()),
                    ok: true,
                    error: None,
                    page_count: 2,
                    inspected_pages: 2,
                    extracted_text_chars: 24,
                    truncated: false,
                    has_incomplete_pages: true,
                    outcome: Some(ContentOutcome::Complete),
                    warning_kind: Some(PdfWarningKind::PartialPageErrors),
                    page_starts: vec![(1, 0)],
                    document_tail_start: None,
                    layout: None,
                    sandbox_probe: false,
                    sandbox_posture: None,
                },
                content: "## Page 1\n\nPage one text.".into(),
            },
            &find_opts,
            &crate::extract::ProjectionContext::default(),
        )
        .unwrap();
        assert!(mixed_find.document.is_source_incomplete());
        let mixed_fr = mixed_find.document.find_result.as_ref().unwrap();
        assert!(!mixed_fr.complete && !mixed_fr.certified_absent);
        assert!(mixed_find
            .document
            .content
            .contains("absence not certified"));

        let mixed_focus = finalize_pdf_worker_response(
            PdfWorkerResponse {
                meta: PdfWorkerResponseMeta {
                    title: Some("Mixed".into()),
                    ok: true,
                    error: None,
                    page_count: 2,
                    inspected_pages: 2,
                    extracted_text_chars: 24,
                    truncated: false,
                    has_incomplete_pages: true,
                    outcome: Some(ContentOutcome::Complete),
                    warning_kind: None,
                    page_starts: vec![(1, 0)],
                    document_tail_start: None,
                    layout: None,
                    sandbox_probe: false,
                    sandbox_posture: None,
                },
                content: "## Page 1\n\nPage one text.".into(),
            },
            &focus_opts,
            &crate::extract::ProjectionContext::default(),
        )
        .unwrap();
        let warn = mixed_focus.document.warning.as_deref().unwrap_or("");
        assert!(
            warn.contains("focus literal missing from excerpt")
                && !warn.contains("absent from entire extracted document"),
            "{warn:?}"
        );

        // 3. Complete text PDF certifies absence cleanly.
        let complete = finalize_pdf_worker_response(
            PdfWorkerResponse {
                meta: PdfWorkerResponseMeta {
                    title: Some("Complete".into()),
                    ok: true,
                    error: None,
                    page_count: 1,
                    inspected_pages: 1,
                    extracted_text_chars: 24,
                    truncated: false,
                    has_incomplete_pages: false,
                    outcome: Some(ContentOutcome::Complete),
                    warning_kind: None,
                    page_starts: vec![(1, 0)],
                    document_tail_start: None,
                    layout: None,
                    sandbox_probe: false,
                    sandbox_posture: None,
                },
                content: "## Page 1\n\nPage one text.".into(),
            },
            &find_opts,
            &crate::extract::ProjectionContext::default(),
        )
        .unwrap();
        assert!(!complete.document.is_source_incomplete());
        let complete_fr = complete.document.find_result.as_ref().unwrap();
        assert!(complete_fr.complete && complete_fr.certified_absent);

        // 4. End-to-end `extract_pdf_in_worker` on a real 2-page PDF (Page 1 text + Page 2 scanned image).
        let text_stream = "BT /F1 12 Tf 72 720 Td (Visible text on page one.) Tj ET\n";
        let img_stream = "q\n200 0 0 200 72 500 cm\n/Im0 Do\nQ\n";
        let img_data = "ABC";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Im0 8 0 R >> >> /Contents 7 0 R >>".to_string(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
            format!("<< /Length {} >>\nstream\n{}endstream", text_stream.len(), text_stream),
            format!("<< /Length {} >>\nstream\n{}endstream", img_stream.len(), img_stream),
            format!(
                "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n{}endstream",
                img_data.len(),
                img_data
            ),
        ];
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::with_capacity(objects.len());
        for (idx, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", idx + 1).as_bytes());
        }
        let xref_offset = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        let worker_req = PdfWorkerRequestHeader {
            format: PdfWorkerFormat::Markdown,
            max_pages: MAX_PDF_PAGES,
            max_text_bytes: MAX_PDF_TEXT_BYTES,
            strip_concealed_unicode: true,
        };
        let worker_resp = extract_pdf_in_worker(&worker_req, pdf);
        assert!(worker_resp.meta.ok);
        assert!(worker_resp.meta.has_incomplete_pages);
        assert_eq!(worker_resp.meta.outcome, Some(ContentOutcome::Complete));
        let mixed_real = finalize_pdf_worker_response(
            worker_resp,
            &find_opts,
            &crate::extract::ProjectionContext::default(),
        )
        .unwrap();
        assert!(mixed_real.document.is_source_incomplete());
        let real_fr = mixed_real.document.find_result.as_ref().unwrap();
        assert!(!real_fr.complete && !real_fr.certified_absent);
    }
    #[test]
    fn demote_pdf_page_headings_shifts_headings_under_page_h2_and_skips_fences() {
        let input = "# Title\n\n## Intro\n\n```md\n# Inside fence\n```\n\n##### Deep\n";
        let out = demote_nested_headings(input);
        assert!(out.contains("### Title"));
        assert!(out.contains("#### Intro"));
        assert!(out.contains("# Inside fence"));
        assert!(out.contains("###### Deep"));
    }

    #[test]
    fn sample_process_rss_bytes_reports_nonzero_for_current_process() {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let rss = sample_process_rss_bytes(std::process::id())
                .expect("RSS sampling should succeed for current process");
            assert!(
                rss > 1024 * 1024,
                "expected >1 MiB RSS for test runner, got {rss}"
            );
        }
    }

    #[test]
    fn fuzz_parse_pdf_bytes_enforces_semantic_invariants_across_encrypted_multipage_and_concealed()
    {
        // 1. Encrypted PDF fails closed without tripping the oracle.
        let encrypted = {
            let mut out = Vec::new();
            let objects = [
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>",
                "<< /Filter /Standard /V 1 /R 2 /O <0000000000000000000000000000000000000000000000000000000000000000> /U <0000000000000000000000000000000000000000000000000000000000000000> /P -4 >>",
            ];
            out.extend_from_slice(b"%PDF-1.4\n");
            let mut offsets = Vec::new();
            for (i, body) in objects.iter().enumerate() {
                offsets.push(out.len());
                out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
            }
            let xref = out.len();
            out.extend_from_slice(
                format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
            );
            for off in offsets {
                out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
            }
            out.extend_from_slice(
                format!(
                    "trailer\n<< /Size {} /Root 1 0 R /Encrypt 4 0 R /ID [<0123456789abcdef> <0123456789abcdef>] >>\nstartxref\n{xref}\n%%EOF\n",
                    objects.len() + 1
                )
                .as_bytes(),
            );
            out
        };
        fuzz_parse_pdf_bytes(&encrypted);

        // 2. 20-page PDF exceeds fuzz max_pages=16 (total page_count=20 > 16, inspected=16 <= 16).
        let mut objects: Vec<String> = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            String::new(), // placeholder for /Pages
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ];
        let mut kids = Vec::new();
        for p in 1..=20 {
            let page_id = objects.len() + 1;
            let content_id = page_id + 1;
            kids.push(format!("{page_id} 0 R"));
            let stream = format!("BT /F1 12 Tf 72 720 Td (Page {p} prose.) Tj ET\n");
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
            ));
            objects.push(format!(
                "<< /Length {} >>\nstream\n{stream}endstream",
                stream.len()
            ));
        }
        objects[1] = format!("<< /Type /Pages /Kids [{}] /Count 20 >>", kids.join(" "));
        let multipage = assemble_test_pdf(&objects);
        fuzz_parse_pdf_bytes(&multipage);

        // 3. PDF carrying concealed bidi override (U+202E) in /Info /Title and /Annots passes zero-concealed oracle.
        let concealed_stream = "BT /F1 12 Tf 72 720 Td (Clean page body.) Tj ET\n";
        let concealed_pdf = assemble_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R /Annots [6 0 R] >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{concealed_stream}endstream",
                concealed_stream.len()
            ),
            "<< /Type /Annot /Subtype /FreeText /Rect [20 40 80 90] /Contents <FEFF004F006B202E0021> >>".into(),
        ]);
        fuzz_parse_pdf_bytes(&concealed_pdf);
    }

    #[test]
    fn round6_pdf_outline_escapes_markdown_link_brackets() {
        let items = vec![crate::extract::pdf_engine::OutlineNode {
            title: "Check callbacks[i](payload) and arr[0]".to_string(),
            page_index: Some(0),
            children: Vec::new(),
        }];
        let mut md_buf = String::new();
        let mut md_emitted = 0usize;
        render_outline_items(&items, 0, true, &mut md_emitted, &mut md_buf);
        assert_eq!(md_emitted, 1);
        assert_eq!(
            md_buf,
            "- Check callbacks\\[i\\](payload) and arr[0] (Page 1)\n"
        );
        let find = crate::extract::find::apply_find(
            &md_buf,
            "payload",
            crate::extract::ExtractionScope::Clean,
            true,
            None,
            false,
        );
        assert_eq!(find.result.total_matches, 1);

        let mut text_buf = String::new();
        let mut text_emitted = 0usize;
        render_outline_items(&items, 0, false, &mut text_emitted, &mut text_buf);
        assert_eq!(
            text_buf,
            "- Check callbacks[i](payload) and arr[0] (Page 1)\n"
        );
    }

    fn assemble_test_pdf(objects: &[String]) -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::with_capacity(objects.len());
        for (idx, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", idx + 1).as_bytes());
        }
        let xref_offset = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    fn partial_layout_pdf(extra: &str) -> Vec<u8> {
        let stream = format!(
            "BT /F1 12 Tf 54 720 Td (Caf\\351 relay inspection.) Tj ET\n\
             BT /F1 12 Tf 54 650 Td (| A visible row |) Tj ET\n\
             BT /F1 12 Tf 54 580 Td (Cooling time is required after shutdown.) Tj ET\n\
             {extra}\n"
        );
        assemble_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        ])
    }

    #[test]
    fn capped_canonical_pdf_matches_fresh_slices_and_range_advice() {
        // Both inputs have partial layout. Only the concealed text also
        // contributes a worker warning before the display's table advice.
        for (extra, concealed) in [
            ("BT /F1 12 Tf 3 Tr 54 510 Td (Hidden) Tj ET", true),
            ("BT /F1 11 Tf 0 1 -1 0 80 500 Tm (Rotated) Tj ET", false),
        ] {
            let pdf = partial_layout_pdf(extra);
            let project = |options: &ExtractOptions, limit| {
                let response = extract_pdf_in_worker(
                    &PdfWorkerRequestHeader {
                        format: PdfWorkerFormat::Markdown,
                        max_pages: MAX_PDF_PAGES,
                        max_text_bytes: limit,
                        strip_concealed_unicode: true,
                    },
                    pdf.clone(),
                );
                assert!(response.meta.ok);
                finalize_pdf_worker_response(
                    response,
                    options,
                    &crate::extract::ProjectionContext::default(),
                )
                .unwrap()
                .document
            };
            let canonical = ExtractOptions::default();
            let full = project(&canonical, MAX_PDF_TEXT_BYTES);
            assert_eq!(full.is_source_incomplete(), concealed, "{full:?}");
            let advice = crate::extract::structure::TABLE_ADVISORY;
            let warning = full.warning.as_deref().unwrap();
            if concealed {
                assert!(
                    warning.contains("concealed") && warning.contains(advice),
                    "{full:?}"
                );
            } else {
                assert_eq!(warning, advice);
            }
            // Exercise both a worker limit and a later display cut, including cuts
            // on each side of the row and caps too small for a continuation.
            for limit in [MAX_PDF_TEXT_BYTES, full.content.len() - 4] {
                let original = project(&canonical, limit);
                assert_eq!(original.truncated, limit < full.content.len());
                for (cap, reserve) in [
                    (0, 0),
                    (full.content.find('é').unwrap() + 1, 0),
                    (32, 40),
                    (52, 7),
                    (88, 0),
                    (original.content.len(), 0),
                    (4096, 0),
                ] {
                    let options = ExtractOptions {
                        max_bytes: Some(cap),
                        cut_line_bytes: reserve,
                        ..Default::default()
                    };
                    let mut reused = original.clone();
                    cap_canonical_document(&mut reused, &options);
                    let fresh = project(&options, limit);
                    assert_eq!(reused.content, fresh.content);
                    assert_eq!(reused.next_offset, fresh.next_offset);
                    assert_eq!(reused.slice_origin, fresh.slice_origin);
                    assert_eq!(reused.truncated, fresh.truncated);
                    assert_eq!(reused.warning, fresh.warning, "cap={cap}, limit={limit}");
                    assert_eq!(reused.completeness, fresh.completeness);
                    assert_eq!(reused.projected_text_sha256, fresh.projected_text_sha256);
                    assert_eq!(reused.pre_slice_headings, fresh.pre_slice_headings);
                    assert_eq!(reused.structure, fresh.structure);
                }
            }
        }
    }

    #[test]
    fn pdf_extracts_static_annotations_and_acroform_fields_with_dedup_and_safety_guards() {
        let stream = "BT /F1 12 Tf 72 720 Td (Invoice summary.) Tj ET\n";
        let pdf = assemble_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R /AcroForm 9 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R /Annots [6 0 R 7 0 R 8 0 R 10 0 R 11 0 R] >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{stream}endstream",
                stream.len()
            ),
            // 6: FreeText note with author and UTF-16BE /Contents containing concealed bidi override (U+202E)
            "<< /Type /Annot /Subtype /FreeText /Rect [20 40 80 90] /T (Reviewer) /Contents <FEFF0041007000700072006F007600650064202E00200066006F00720020007000610079006D0065006E0074> >>".into(),
            // 7: Link annotation (must be skipped)
            "<< /Type /Annot /Subtype /Link /Rect [10 10 50 20] /Contents (Ignored link text) >>".into(),
            // 8: Popup annotation (must be skipped to avoid duplicating parent markup)
            "<< /Type /Annot /Subtype /Popup /Parent 6 0 R /Contents (Approved for payment) >>".into(),
            // 9: AcroForm referencing widget 10 (shared with /Annots) + parent field 12 + orphan field 13
            "<< /Fields [10 0 R 12 0 R 13 0 R] >>".into(),
            // 10: Widget Tx field with parent 12 (tests hierarchical name + dedup across /Annots & /AcroForm)
            "<< /Type /Annot /Subtype /Widget /Parent 12 0 R /T (full_name) /FT /Tx /V (Ada Lovelace) >>".into(),
            // 11: Checkbox Widget using /AS /Yes
            "<< /Type /Annot /Subtype /Widget /T (agree_terms) /FT /Btn /AS /Yes >>".into(),
            // 12: Parent group dict for field 10
            "<< /T (applicant) /Kids [10 0 R] >>".into(),
            // 13: Orphan AcroForm field not listed in page /Annots
            "<< /FT /Ch /T (tier) /V [(Gold) (Priority)] >>".into(),
        ]);

        let md_req = PdfWorkerRequestHeader {
            format: PdfWorkerFormat::Markdown,
            max_pages: MAX_PDF_PAGES,
            max_text_bytes: MAX_PDF_TEXT_BYTES,
            strip_concealed_unicode: true,
        };
        let md_resp = extract_pdf_in_worker(&md_req, pdf.clone());
        assert!(md_resp.meta.ok);
        assert_eq!(md_resp.meta.outcome, Some(ContentOutcome::Complete));
        assert!(
            !md_resp.meta.has_incomplete_pages,
            "pure text annotations & fields without /AP or images should stay complete"
        );
        assert!(
            md_resp.content.contains("Invoice summary."),
            "{}",
            md_resp.content
        );
        assert!(
            md_resp.content.contains("### Annotations"),
            "{}",
            md_resp.content
        );
        assert!(
            md_resp
                .content
                .contains("- [Reviewer] Approved for payment"),
            "concealed unicode should be stripped: {}",
            md_resp.content
        );
        assert!(!md_resp.content.contains("Ignored link text"));
        assert_eq!(
            md_resp.content.matches("Approved for payment").count(),
            1,
            "popup must not duplicate parent markup text"
        );
        assert!(
            md_resp.content.contains("### Form Fields"),
            "{}",
            md_resp.content
        );
        assert!(
            md_resp
                .content
                .contains("- **applicant.full_name:** Ada Lovelace"),
            "{}",
            md_resp.content
        );
        assert_eq!(
            md_resp.content.matches("Ada Lovelace").count(),
            1,
            "widget shared by /Annots and /AcroForm must emit once"
        );
        assert!(
            md_resp.content.contains("- **agree_terms:** Yes"),
            "{}",
            md_resp.content
        );
        assert!(
            md_resp
                .content
                .contains("## Form Fields\n\n- **tier:** Gold, Priority"),
            "{}",
            md_resp.content
        );
        assert_eq!(
            md_resp.meta.document_tail_start,
            md_resp
                .content
                .find("## Form Fields\n\n- **tier:** Gold, Priority")
        );

        // Text format renders bracketed headings.
        let txt_req = PdfWorkerRequestHeader {
            format: PdfWorkerFormat::Text,
            ..md_req
        };
        let txt_resp = extract_pdf_in_worker(&txt_req, pdf);
        assert_eq!(txt_resp.meta.document_tail_start, None);
        assert!(txt_resp.content.contains("[Annotations]"));
        assert!(txt_resp.content.contains("[Form Fields]"));
        assert!(txt_resp
            .content
            .contains("- applicant.full_name: Ada Lovelace"));
    }

    #[test]
    fn pdf_stamp_ap_and_cyclic_acroform_keep_certified_absent_false_without_looping() {
        let stream = "BT /F1 12 Tf 72 720 Td (Base contract.) Tj ET\n";
        let pdf = assemble_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R /AcroForm 8 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R /Annots [6 0 R 7 0 R] >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{stream}endstream",
                stream.len()
            ),
            // 6: Opaque /Stamp annotation without text
            "<< /Type /Annot /Subtype /Stamp /Rect [0 0 100 50] /Name /Confidential >>".into(),
            // 7: Cyclic widget /Parent pointing to itself
            "<< /Type /Annot /Subtype /Widget /Parent 7 0 R /T (loop_field) /FT /Tx /V (SafeValue) >>".into(),
            // 8: Cyclic AcroForm /Fields pointing back to itself
            "<< /Fields [9 0 R] >>".into(),
            "<< /T (cycle) /Kids [9 0 R] >>".into(),
        ]);

        let req = PdfWorkerRequestHeader {
            format: PdfWorkerFormat::Markdown,
            max_pages: MAX_PDF_PAGES,
            max_text_bytes: MAX_PDF_TEXT_BYTES,
            strip_concealed_unicode: true,
        };
        let resp = extract_pdf_in_worker(&req, pdf);
        assert!(resp.meta.ok);
        assert!(resp.meta.has_incomplete_pages);
        assert!(resp.content.contains("SafeValue"), "{}", resp.content);

        let find_opts = ExtractOptions {
            find: Some("UnmentionedClause".into()),
            ..Default::default()
        };
        let finalized = finalize_pdf_worker_response(
            resp,
            &find_opts,
            &crate::extract::ProjectionContext::default(),
        )
        .unwrap();
        let fr = finalized.document.find_result.as_ref().unwrap();
        assert!(!fr.complete && !fr.certified_absent);
    }
}
