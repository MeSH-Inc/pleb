//! Optional local reader. Native preflight owns document admission (including encryption).
use super::*;
use crate::extract::{escape_md_link_brackets, sanitize_terminal_text};
use tokio::sync::oneshot::Sender;

#[derive(Deserialize)]
struct Document {
    format: String,
    profile: String,
    sha256: String,
    page_count: usize,
    certified_absent: bool,
    status: String,
    pages: Vec<Page>,
}

#[derive(Deserialize)]
struct Page {
    number: usize,
    text: String,
    issues: Vec<String>,
}

type Response = std::result::Result<PdfWorkerResponse, PdfWorkerError>;

pub(super) async fn read(
    src: &[u8],
    request: &PdfWorkerRequestHeader,
    native: PdfWorkerResponse,
    deadline: tokio::time::Instant,
    receiver: &mut Sender<Response>,
    rss_limit: u64,
) -> Response {
    let Some(exe) = std::env::var_os("PDF_ENGINE") else {
        return Ok(native);
    };
    if !Path::new(&exe).is_absolute() || native.meta.page_count > MAX_PDF_PAGES {
        return Err(PdfWorkerError::WorkerFailed);
    }
    let mut cmd = Command::new(exe);
    cmd.env_clear()
        .process_group(0)
        .args([
            "read",
            "-",
            "--format",
            "compact",
            "--max-pages",
            &MAX_PDF_PAGES.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(directory) = std::env::var_os("PDF_ENGINE_QUEUE") {
        if !Path::new(&directory).is_absolute() {
            return Err(PdfWorkerError::WorkerFailed);
        }
        // Return the observed layers before the foreground watchdog fires. The
        // queue owns its own process group and can finish after this read.
        cmd.env("PDF_ENGINE_QUEUE", directory)
            .args(["--wait-ms", "12000"]);
    }
    for key in [
        "PATH",
        "HOME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "PDF_ENGINE_CACHE",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    let mut child = cmd.spawn().map_err(|_| PdfWorkerError::WorkerFailed)?;
    let pid = child.id().ok_or(PdfWorkerError::WorkerFailed)?;
    let exchange = async {
        let mut input = child.stdin.take().ok_or(PdfWorkerError::WorkerFailed)?;
        // Allow JSON escaping, never collect unbounded worker output.
        let limit = MAX_PDF_TEXT_BYTES * 2;
        let mut output = child
            .stdout
            .take()
            .ok_or(PdfWorkerError::WorkerFailed)?
            .take((limit + 1) as u64);
        let mut bytes = Vec::new();
        let send = async {
            input.write_all(src).await?;
            drop(input);
            Ok::<_, std::io::Error>(())
        };
        tokio::try_join!(send, output.read_to_end(&mut bytes))
            .map_err(|_| PdfWorkerError::WorkerFailed)?;
        if bytes.len() > limit || !child.wait().await.is_ok_and(|s| s.success()) {
            return Err(PdfWorkerError::WorkerFailed);
        }
        decode(&bytes, src, request, native.meta)
    };
    let over_limit = async {
        loop {
            tokio::time::sleep(PDF_WATCHDOG_POLL_INTERVAL).await;
            if rss_limit != 0 && sample_process_rss_bytes(pid).is_some_and(|n| n > rss_limit) {
                break;
            }
        }
    };
    let result = tokio::select! {
        _=receiver.closed()=>Err(PdfWorkerError::WorkerFailed),
        _=over_limit=>Err(PdfWorkerError::WorkerFailed),
        _=tokio::time::sleep_until(deadline)=>Err(PdfWorkerError::Timeout),
        result=exchange=>result,
    };
    if child.id().is_some() {
        // SAFETY: the child is the leader of a fresh process group and has not
        // been reaped. Include any OCR helpers on cancellation or overflow.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
        let _ = child.wait().await;
    }
    result
}

fn decode(
    bytes: &[u8],
    src: &[u8],
    req: &PdfWorkerRequestHeader,
    mut meta: PdfWorkerResponseMeta,
) -> Response {
    let doc: Document = serde_json::from_slice(bytes).map_err(|_| PdfWorkerError::WorkerFailed)?;
    let partial = doc.pages.iter().any(|p| !p.issues.is_empty());
    if doc.format != "pdf-engine-v1"
        || doc.profile != "auto"
        || doc.certified_absent
        || doc.sha256 != crate::sha256_hex(src)
        || doc.page_count != meta.page_count
        || doc.pages.len() != doc.page_count
        || doc.status != if partial { "partial" } else { "ok" }
    {
        return Err(PdfWorkerError::WorkerFailed);
    }
    meta.page_starts.clear();
    meta.extracted_text_chars = 0;
    meta.truncated = false;
    // Report what was read without promoting text or OCR to a PDF-wide absence proof.
    meta.has_incomplete_pages = true;
    let pending = doc
        .pages
        .iter()
        .any(|page| page.issues.iter().any(|issue| issue == "ocr-pending"));
    meta.warning_kind = if pending {
        Some(PdfWarningKind::OcrPending)
    } else {
        partial.then_some(PdfWarningKind::UnresolvedLayers)
    };
    let md = req.format == PdfWorkerFormat::Markdown;
    let mut content = String::new();
    for (idx, page) in doc.pages.into_iter().enumerate() {
        if page.number != idx + 1 {
            return Err(PdfWorkerError::WorkerFailed);
        }
        let mut text = sanitize_terminal_text(&page.text).into_owned();
        if req.strip_concealed_unicode {
            super::super::strip_concealed_unicode(&mut text);
        }
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        if md {
            meta.page_starts.push((page.number, content.len()));
            content.push_str(&format!("## Page {}\n\n", page.number));
            content.push_str(&demote_nested_headings(&escape_md_link_brackets(text)));
        } else {
            content.push_str(&format!("[Page {}]\n{}", page.number, text));
        }
        meta.extracted_text_chars += text.chars().filter(|c| !c.is_whitespace()).count();
        if content.len() > req.max_text_bytes {
            return Err(PdfWorkerError::WorkerFailed);
        }
    }
    meta.outcome = Some(if content.is_empty() {
        meta.warning_kind
            .get_or_insert(PdfWarningKind::NoExtractableText);
        ContentOutcome::IncompleteShell
    } else {
        ContentOutcome::Complete
    });
    Ok(PdfWorkerResponse { meta, content })
}
