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

use crate::extract::markdown::{split_atx_heading, FenceLine, FenceTracker};
use crate::extract::{floor_char_boundary, ExtractOptions, ExtractedDocument, OutputFormat};
use crate::fetch::{ContentOutcome, UnsupportedContentReason};
use crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES;

pub const MAX_PDF_PAGES: usize = 200;
pub const MAX_PDF_TEXT_BYTES: usize = 4 * 1024 * 1024;
pub const PDF_EXTRACT_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_CONCURRENT_PDF_WORKERS: usize = 2;

const MAX_WORKER_HEADER_BYTES: usize = 16 * 1024;
const MAX_WORKER_META_BYTES: usize = 64 * 1024;
const MAX_OUTLINE_ITEMS: usize = 64;
const MAX_OUTLINE_DEPTH: usize = 3;

const WORKER_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "TMPDIR",
    "HOME",
    "LANG",
    "LC_ALL",
    "PLEB_TEST_PDF_WORKER_SLEEP_MS",
];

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
}

impl PdfWarningKind {
    pub fn message(self) -> &'static str {
        match self {
            Self::OutputTruncated => {
                "PDF text extraction reached the maximum output size limit; remaining pages were omitted"
            }
            Self::PageCapExceeded => {
                "PDF page count exceeded the 200-page extraction cap; remaining pages were omitted"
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
        }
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

impl PdfWorkerError {
    pub fn into_unsupported_reason(self) -> UnsupportedContentReason {
        match self {
            Self::Encrypted => UnsupportedContentReason::EncryptedPdf,
            Self::Timeout => UnsupportedContentReason::PdfWorkerTimeout,
            Self::ParseError | Self::WorkerFailed => UnsupportedContentReason::PdfParseError,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PdfWorkerFormat {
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

#[derive(Debug, Serialize, Deserialize)]
struct PdfWorkerResponseMeta {
    ok: bool,
    #[serde(default)]
    error: Option<PdfWorkerError>,
    #[serde(default)]
    page_count: usize,
    #[serde(default)]
    extracted_text_chars: usize,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    outcome: Option<ContentOutcome>,
    #[serde(default)]
    warning_kind: Option<PdfWarningKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    page_starts: Vec<(usize, usize)>,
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
    extract_pdf_for_document(pdf_bytes, options, worker_executable, false).await
}

pub(crate) async fn extract_pdf_for_document(
    pdf_bytes: &[u8],
    options: &ExtractOptions,
    worker_executable: Option<&Path>,
    redact_authenticated_misses: bool,
) -> std::result::Result<PdfExtractionResult, PdfWorkerError> {
    extract_pdf_worker(
        pdf_bytes,
        options,
        worker_executable,
        PDF_EXTRACT_TIMEOUT,
        redact_authenticated_misses,
    )
    .await
}

pub async fn extract_pdf_supervised_with_timeout(
    pdf_bytes: &[u8],
    options: &ExtractOptions,
    worker_executable: Option<&Path>,
    timeout: Duration,
) -> std::result::Result<PdfExtractionResult, PdfWorkerError> {
    extract_pdf_worker(pdf_bytes, options, worker_executable, timeout, false).await
}

async fn extract_pdf_worker(
    pdf_bytes: &[u8],
    options: &ExtractOptions,
    worker_executable: Option<&Path>,
    timeout: Duration,
    redact_authenticated_misses: bool,
) -> std::result::Result<PdfExtractionResult, PdfWorkerError> {
    if pdf_bytes.len() > DEFAULT_PDF_MAX_RESPONSE_BYTES {
        return Err(PdfWorkerError::ParseError);
    }
    let exe = resolve_pdf_worker_executable(worker_executable)
        .map_err(|_| PdfWorkerError::WorkerFailed)?;

    let permit = worker_semaphore()
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| PdfWorkerError::WorkerFailed)?;

    let worker_format = match options.format {
        OutputFormat::Markdown => PdfWorkerFormat::Markdown,
        OutputFormat::Text | OutputFormat::Html | OutputFormat::Axtree => PdfWorkerFormat::Text,
    };
    let req_header = PdfWorkerRequestHeader {
        format: worker_format,
        max_pages: MAX_PDF_PAGES,
        max_text_bytes: MAX_PDF_TEXT_BYTES,
        strip_concealed_unicode: super::strips_concealed_unicode(options),
    };
    let header_bytes = serde_json::to_vec(&req_header).map_err(|_| PdfWorkerError::WorkerFailed)?;
    let pdf_owned = pdf_bytes.to_vec();

    // A dedicated supervisor task owns BOTH the child handle and the concurrency permit
    // through kill + reap, so caller cancellation cannot release semaphore capacity
    // before the child OS process terminates and is reaped.
    let (mut res_tx, res_rx) =
        tokio::sync::oneshot::channel::<std::result::Result<PdfWorkerResponse, PdfWorkerError>>();
    tokio::spawn(async move {
        let _permit = permit;
        let deadline = tokio::time::Instant::now() + timeout;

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

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(_) => {
                let _ = res_tx.send(Err(PdfWorkerError::WorkerFailed));
                return;
            }
        };

        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let _ = res_tx.send(Err(PdfWorkerError::WorkerFailed));
            return;
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let _ = res_tx.send(Err(PdfWorkerError::WorkerFailed));
            return;
        };

        let run_worker = async {
            let header_len =
                u32::try_from(header_bytes.len()).map_err(|_| PdfWorkerError::WorkerFailed)?;
            let pdf_len = u32::try_from(pdf_owned.len()).map_err(|_| PdfWorkerError::ParseError)?;

            let write_fut = async {
                stdin.write_all(&header_len.to_be_bytes()).await?;
                stdin.write_all(&header_bytes).await?;
                stdin.write_all(&pdf_len.to_be_bytes()).await?;
                stdin.write_all(&pdf_owned).await?;
                stdin.flush().await?;
                drop(stdin);
                Ok::<(), std::io::Error>(())
            };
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
                if body_len > MAX_PDF_TEXT_BYTES {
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

            let (write_res, read_res) = tokio::join!(write_fut, read_fut);
            let _ = write_res;
            let (meta_buf, body_buf) = read_res.map_err(|_| PdfWorkerError::WorkerFailed)?;
            let meta: PdfWorkerResponseMeta =
                serde_json::from_slice(&meta_buf).map_err(|_| PdfWorkerError::WorkerFailed)?;
            let content = String::from_utf8(body_buf).map_err(|_| PdfWorkerError::WorkerFailed)?;
            Ok(PdfWorkerResponse { meta, content })
        };

        let outcome = tokio::select! {
            biased;
            _ = res_tx.closed() => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return;
            }
            res = tokio::time::timeout_at(deadline, async {
                let resp = run_worker.await?;
                let status = child.wait().await.map_err(|_| PdfWorkerError::WorkerFailed)?;
                if !resp.meta.ok {
                    return Err(resp.meta.error.unwrap_or(PdfWorkerError::ParseError));
                }
                if !status.success() {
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

    let resp = res_rx.await.map_err(|_| PdfWorkerError::WorkerFailed)??;

    let page_starts = resp.meta.page_starts;
    let raw_content = if options.format == OutputFormat::Html {
        let escaped = resp
            .content
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!("<article><pre>{escaped}</pre></article>")
    } else {
        resp.content
    };

    let draft = super::ExtractedDocumentDraft::from(
        ExtractedDocument::plain(None, raw_content, resp.meta.truncated)
            .with_warning(resp.meta.warning_kind.map(|w| w.message().to_string())),
    );
    let doc = draft.finish(options, false, false, redact_authenticated_misses);

    Ok(PdfExtractionResult {
        document: doc,
        content_outcome: resp.meta.outcome.unwrap_or(ContentOutcome::Complete),
        warning_kind: resp.meta.warning_kind,
        page_count: resp.meta.page_count,
        page_starts,
    })
}

/// Entry point for the hidden `pleb --internal-pdf-extract` child worker.
pub fn run_pdf_worker_stdio() -> i32 {
    apply_worker_rlimits();

    let resp = match read_worker_request() {
        Ok((req, pdf_bytes)) => {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                extract_pdf_in_worker(&req, pdf_bytes)
            })) {
                Ok(r) => r,
                Err(_) => error_response(PdfWorkerError::ParseError),
            }
        }
        Err(err) => error_response(err),
    };

    if write_worker_response(&resp).is_ok() {
        0
    } else {
        1
    }
}

fn apply_worker_rlimits() {
    #[cfg(unix)]
    unsafe {
        // Best-effort soft resource limits (some OS/sandbox configurations disallow raising/setting RLIMIT_AS).
        let cpu = libc::rlimit {
            rlim_cur: 20,
            rlim_max: 25,
        };
        let _ = libc::setrlimit(libc::RLIMIT_CPU, &cpu);

        #[cfg(target_os = "linux")]
        {
            let mem = libc::rlimit {
                rlim_cur: 1024 * 1024 * 1024,
                rlim_max: 1024 * 1024 * 1024,
            };
            let _ = libc::setrlimit(libc::RLIMIT_AS, &mem);
        }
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
    if pdf_len == 0 || pdf_len > DEFAULT_PDF_MAX_RESPONSE_BYTES {
        return Err(PdfWorkerError::ParseError);
    }
    let mut pdf_bytes = vec![0u8; pdf_len];
    stdin
        .read_exact(&mut pdf_bytes)
        .map_err(|_| PdfWorkerError::ParseError)?;

    Ok((req, pdf_bytes))
}

fn error_response(err: PdfWorkerError) -> PdfWorkerResponse {
    PdfWorkerResponse {
        meta: PdfWorkerResponseMeta {
            ok: false,
            error: Some(err),
            page_count: 0,
            extracted_text_chars: 0,
            truncated: false,
            outcome: None,
            warning_kind: None,
            page_starts: Vec::new(),
        },
        content: String::new(),
    }
}

fn write_worker_response(resp: &PdfWorkerResponse) -> Result<()> {
    let encoded_meta = serde_json::to_vec(&resp.meta)?;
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

fn sanitize_outline_title(raw: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in raw.chars() {
        if out.chars().count() >= 120 {
            out.push('…');
            break;
        }
        if matches!(ch, '\n' | '\r' | '\t') || ch.is_control() {
            if !out.is_empty() && !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            last_space = ch == ' ';
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn render_outline_items(
    items: &[pdf_oxide::outline::OutlineItem],
    depth: usize,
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
            let page_suffix = match &item.dest {
                Some(pdf_oxide::outline::Destination::PageIndex(idx)) => {
                    format!(" (Page {})", idx + 1)
                }
                _ => String::new(),
            };
            out.push_str(&format!("{indent}- {title}{page_suffix}\n"));
            *emitted += 1;
        }
        if !item.children.is_empty() {
            render_outline_items(&item.children, depth + 1, emitted, out);
        }
    }
}

/// Demote Markdown ATX headings inside a PDF page so `## Page <n>` remains the
/// unambiguous top-level section boundary (`#` -> `###`, `##` -> `####`, clamped to `######`).
pub(crate) fn demote_pdf_page_headings(md: &str) -> String {
    let mut out = String::with_capacity(md.len() + 32);
    let mut fence = FenceTracker::default();
    let mut first = true;
    for line in md.lines() {
        if !first {
            out.push('\n');
        }
        first = false;
        let is_outside = matches!(fence.step(line), FenceLine::Outside);
        if is_outside {
            let trimmed_start = line.trim_start();
            if let Some((level, _, title)) = split_atx_heading(trimmed_start) {
                let demoted = usize::from((level + 2).min(6));
                let hashes = "#".repeat(demoted);
                out.push_str(&hashes);
                out.push(' ');
                out.push_str(title);
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

fn extract_pdf_in_worker(req: &PdfWorkerRequestHeader, pdf_bytes: Vec<u8>) -> PdfWorkerResponse {
    let doc = match pdf_oxide::PdfDocument::from_bytes(pdf_bytes) {
        Ok(d) => d,
        Err(_) => return error_response(PdfWorkerError::ParseError),
    };

    // Spec §5.2: check encryption BEFORE page counting or conversion; reject all
    // encrypted PDFs (including empty-password encrypted PDFs).
    if doc.is_encrypted() {
        return error_response(PdfWorkerError::Encrypted);
    }

    let page_count = match doc.page_count() {
        Ok(n) => n,
        Err(_) => return error_response(PdfWorkerError::ParseError),
    };

    let max_pages = req.max_pages.min(MAX_PDF_PAGES);
    let max_text_bytes = req.max_text_bytes.min(MAX_PDF_TEXT_BYTES);
    let pages_to_inspect = page_count.min(max_pages);
    let is_md = req.format == PdfWorkerFormat::Markdown;

    let mut out = String::new();
    let mut truncated = false;
    let mut warning_kind: Option<PdfWarningKind> = None;

    if let Ok(Some(outline)) = doc.get_outline() {
        let mut outline_buf = String::new();
        let mut emitted = 0usize;
        render_outline_items(&outline, 0, &mut emitted, &mut outline_buf);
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

    let conv_opts = pdf_oxide::converters::ConversionOptions {
        strip_running_headers_footers: false,
        include_images: false,
        reading_order_mode: pdf_oxide::converters::ReadingOrderMode::ColumnAware,
        ..pdf_oxide::converters::ConversionOptions::default()
    };

    let mut extracted_text_chars = 0usize;
    let mut failed_pages = 0usize;
    let mut page_starts = Vec::new();

    for page_idx in 0..pages_to_inspect {
        // The Markdown converter can fabricate an OCR notice for an empty page.
        // Count source text before deciding whether to emit any page content.
        let visible_chars = if is_md && req.strip_concealed_unicode {
            doc.extract_text(page_idx).map(|text| {
                Some(
                    text.chars()
                        .filter(|&ch| !ch.is_whitespace() && !super::is_concealed_unicode(ch))
                        .count(),
                )
            })
        } else {
            Ok(None)
        };
        let page = visible_chars.and_then(|visible_chars| {
            if visible_chars == Some(0) {
                return Ok((String::new(), 0));
            }
            let mut page_text = if is_md {
                doc.to_markdown(page_idx, &conv_opts)?
            } else {
                doc.extract_text(page_idx)?
            };
            if req.strip_concealed_unicode {
                super::strip_concealed_unicode(&mut page_text);
            }
            let characters = visible_chars
                .unwrap_or_else(|| page_text.chars().filter(|ch| !ch.is_whitespace()).count());
            Ok((page_text, characters))
        });
        let (page_text, non_ws) = match page {
            Ok(page) => page,
            Err(_) => {
                failed_pages += 1;
                if page_count <= 1 {
                    return error_response(PdfWorkerError::ParseError);
                }
                continue;
            }
        };
        if non_ws == 0 {
            continue;
        }
        let trimmed = page_text.trim();
        extracted_text_chars = extracted_text_chars.saturating_add(non_ws);

        let formatted_body = if is_md {
            demote_pdf_page_headings(trimmed)
        } else {
            trimmed.to_string()
        };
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

    if extracted_text_chars == 0 && failed_pages > 0 {
        return error_response(PdfWorkerError::ParseError);
    }

    let all_pages_inspected = page_count <= max_pages && !truncated && failed_pages == 0;
    let outcome = if extracted_text_chars > 0 {
        if warning_kind.is_none() && page_count > max_pages {
            truncated = true;
            warning_kind = Some(PdfWarningKind::PageCapExceeded);
        } else if warning_kind.is_none() && failed_pages > 0 {
            warning_kind = Some(PdfWarningKind::PartialPageErrors);
        }
        ContentOutcome::Complete
    } else if all_pages_inspected {
        let has_images = (0..pages_to_inspect).any(|idx| {
            doc.page_image_handles(idx)
                .is_ok_and(|imgs| !imgs.is_empty())
        });
        if has_images {
            warning_kind = Some(PdfWarningKind::ImageOnly);
            ContentOutcome::ImageOnlyDocument
        } else {
            warning_kind = Some(PdfWarningKind::NoExtractableText);
            ContentOutcome::IncompleteShell
        }
    } else {
        if page_count > max_pages {
            truncated = true;
            warning_kind = Some(PdfWarningKind::PageCapExceeded);
        } else {
            warning_kind = Some(PdfWarningKind::NoExtractableText);
        }
        ContentOutcome::IncompleteShell
    };

    let content = out.trim_end().to_owned();
    page_starts.retain(|&(_, start)| start < content.len());
    PdfWorkerResponse {
        meta: PdfWorkerResponseMeta {
            ok: true,
            error: None,
            page_count,
            extracted_text_chars,
            truncated,
            outcome: Some(outcome),
            warning_kind,
            page_starts,
        },
        content,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demote_pdf_page_headings_shifts_headings_under_page_h2_and_skips_fences() {
        let input = "# Title\n\n## Intro\n\n```md\n# Inside fence\n```\n\n##### Deep\n";
        let out = demote_pdf_page_headings(input);
        assert!(out.contains("### Title"));
        assert!(out.contains("#### Intro"));
        assert!(out.contains("# Inside fence"));
        assert!(out.contains("###### Deep"));
    }
}
