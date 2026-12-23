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
use crate::fetch::{ContentOutcome, UnsupportedContentReason};
use crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES;

pub const MAX_PDF_PAGES: usize = 200;
pub const MAX_PDF_TEXT_BYTES: usize = 4 * 1024 * 1024;
pub const PDF_EXTRACT_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_CONCURRENT_PDF_WORKERS: usize = 2;
pub const MAX_PDF_WORKER_RSS_BYTES: u64 = 512 * 1024 * 1024;
pub const PDF_WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(100);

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
    InvisibleTextSuppressed,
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
            Self::InvisibleTextSuppressed => {
                "suppressed invisible or concealed PDF text (e.g., 3 Tr, 0 Tf, off-CropBox, or white-on-white) on one or more pages; verify visually if this document contains scanned OCR overlays"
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PdfSandboxPosture {
    #[serde(rename = "seccomp-allowlist")]
    SeccompAllowlist,
    #[serde(rename = "seatbelt")]
    Seatbelt,
    #[serde(rename = "rlimit-only")]
    RlimitOnly,
    #[serde(rename = "degraded-enosys")]
    DegradedEnosys,
}

impl PdfSandboxPosture {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SeccompAllowlist => "seccomp-allowlist",
            Self::Seatbelt => "seatbelt",
            Self::RlimitOnly => "rlimit-only",
            Self::DegradedEnosys => "degraded-enosys",
        }
    }

    pub fn is_kernel_enforced(self) -> bool {
        matches!(self, Self::SeccompAllowlist | Self::Seatbelt)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PdfSandboxStatus {
    pub posture: PdfSandboxPosture,
    pub kernel_enforced: bool,
    pub rlimits_enforced: bool,
    pub detail: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PdfWorkerResponseMeta {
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
        MAX_PDF_WORKER_RSS_BYTES,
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
    extract_pdf_worker(
        pdf_bytes,
        options,
        worker_executable,
        timeout,
        MAX_PDF_WORKER_RSS_BYTES,
        false,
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
        false,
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
        OutputFormat::Text | OutputFormat::Html => PdfWorkerFormat::Text,
    };
    let req_header = PdfWorkerRequestHeader {
        format: worker_format,
        max_pages: MAX_PDF_PAGES,
        max_text_bytes: MAX_PDF_TEXT_BYTES,
        strip_concealed_unicode: super::strips_concealed_unicode(options),
    };
    let header_bytes = serde_json::to_vec(&req_header).map_err(|_| PdfWorkerError::WorkerFailed)?;
    let header_len = u32::try_from(header_bytes.len()).map_err(|_| PdfWorkerError::WorkerFailed)?;
    let pdf_len = u32::try_from(pdf_bytes.len()).map_err(|_| PdfWorkerError::ParseError)?;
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
    let resp = outcome.map_err(|_| PdfWorkerError::WorkerFailed)??;
    Ok(finalize_pdf_worker_response(
        resp,
        options,
        redact_authenticated_misses,
    ))
}

fn finalize_pdf_worker_response(
    resp: PdfWorkerResponse,
    options: &ExtractOptions,
    redact_authenticated_misses: bool,
) -> PdfExtractionResult {
    let page_starts = resp.meta.page_starts;
    let content_outcome = resp.meta.outcome.unwrap_or(ContentOutcome::Complete);
    let raw_content = if options.format == OutputFormat::Html {
        let escaped = quick_xml::escape::partial_escape(&resp.content);
        format!("<article><pre>{escaped}</pre></article>")
    } else {
        resp.content
    };

    let mut raw_doc = ExtractedDocument::plain(resp.meta.title, raw_content, resp.meta.truncated)
        .with_warning(resp.meta.warning_kind.map(|w| w.message().to_string()));
    raw_doc.mark_incomplete_if(
        resp.meta.has_incomplete_pages,
        super::CompletenessFlags::SCANNED_PDF_PAGES,
    );
    raw_doc.mark_incomplete_if(
        content_outcome != ContentOutcome::Complete,
        super::CompletenessFlags::INCOMPLETE_SHELL,
    );
    let mut draft = super::ExtractedDocumentDraft::from(raw_doc);
    if !page_starts.is_empty() {
        draft.selection = super::AppliedSelection::PdfPages;
    }
    let doc = draft.finish(options, false, redact_authenticated_misses);

    PdfExtractionResult {
        document: doc,
        content_outcome,
        warning_kind: resp.meta.warning_kind,
        page_count: resp.meta.page_count,
        page_starts,
        sandbox_posture: resp.meta.sandbox_posture,
    }
}

/// Entry point for the hidden `pleb --internal-pdf-extract` child worker.
pub fn run_pdf_worker_stdio() -> i32 {
    apply_worker_rlimits();

    let resp = match read_worker_request() {
        Ok((req, pdf_bytes)) => match apply_worker_post_stdin_sandbox() {
            Ok(posture) => {
                let mut resp = extract_pdf_in_worker(&req, pdf_bytes);
                resp.meta.sandbox_posture = Some(posture);
                resp
            }
            Err(_) => error_response(PdfWorkerError::WorkerFailed),
        },
        Err(err) => error_response(err),
    };

    if write_worker_response(&resp).is_ok() {
        0
    } else {
        1
    }
}

/// Classic BPF instruction matching Linux `struct sock_filter`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SeccompFilterInsn {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_JSET: u16 = 0x40;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

#[doc(hidden)]
pub const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
#[doc(hidden)]
pub const SECCOMP_RET_ERRNO_EPERM: u32 = 0x0005_0001; // SECCOMP_RET_ERRNO | EPERM (1)
#[doc(hidden)]
pub const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

#[doc(hidden)]
pub const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
#[doc(hidden)]
pub const AUDIT_ARCH_AARCH64: u32 = 0xc000_00b7;
#[doc(hidden)]
pub const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// Tight post-stdin Linux `x86_64` syscall allowlist for pure-safe in-memory PDF extraction.
/// Closes `io_uring_*`, path opens/mutations (`open*`, `truncate`, `fchmodat`, `fchownat`,
/// `utimensat`, `mknodat`, `rmdir`, `*setxattr`), `kill`/`tkill`/`tgkill`, sockets, `exec*`,
/// process creation, and unknown future syscalls by construction.
const LINUX_X86_64_ALLOWED_SYSCALLS: &[u32] = &[
    1,   // write
    3,   // close
    5,   // fstat (fd-only, no path)
    8,   // lseek
    9,   // mmap
    10,  // mprotect
    11,  // munmap
    12,  // brk
    13,  // rt_sigaction
    14,  // rt_sigprocmask
    15,  // rt_sigreturn
    20,  // writev
    24,  // sched_yield
    25,  // mremap
    28,  // madvise
    39,  // getpid
    60,  // exit
    96,  // gettimeofday
    131, // sigaltstack
    186, // gettid
    202, // futex
    219, // restart_syscall
    228, // clock_gettime
    231, // exit_group
    318, // getrandom
];

/// Tight post-stdin Linux `aarch64` syscall allowlist matching `LINUX_X86_64_ALLOWED_SYSCALLS`.
const LINUX_AARCH64_ALLOWED_SYSCALLS: &[u32] = &[
    57,  // close
    62,  // lseek
    64,  // write
    66,  // writev
    80,  // fstat (fd-only, no path)
    93,  // exit
    94,  // exit_group
    98,  // futex
    113, // clock_gettime
    124, // sched_yield
    128, // restart_syscall
    132, // sigaltstack
    134, // rt_sigaction
    135, // rt_sigprocmask
    139, // rt_sigreturn
    169, // gettimeofday
    172, // getpid
    178, // gettid
    214, // brk
    215, // munmap
    216, // mremap
    222, // mmap
    226, // mprotect
    233, // madvise
    278, // getrandom
];

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const _: () = {
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[0] == libc::SYS_write as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[1] == libc::SYS_close as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[2] == libc::SYS_fstat as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[3] == libc::SYS_lseek as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[4] == libc::SYS_mmap as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[5] == libc::SYS_mprotect as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[6] == libc::SYS_munmap as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[7] == libc::SYS_brk as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[8] == libc::SYS_rt_sigaction as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[9] == libc::SYS_rt_sigprocmask as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[10] == libc::SYS_rt_sigreturn as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[11] == libc::SYS_writev as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[12] == libc::SYS_sched_yield as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[13] == libc::SYS_mremap as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[14] == libc::SYS_madvise as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[15] == libc::SYS_getpid as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[16] == libc::SYS_exit as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[17] == libc::SYS_gettimeofday as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[18] == libc::SYS_sigaltstack as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[19] == libc::SYS_gettid as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[20] == libc::SYS_futex as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[21] == libc::SYS_restart_syscall as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[22] == libc::SYS_clock_gettime as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[23] == libc::SYS_exit_group as u32);
    assert!(LINUX_X86_64_ALLOWED_SYSCALLS[24] == libc::SYS_getrandom as u32);
};

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const _: () = {
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[0] == libc::SYS_close as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[1] == libc::SYS_lseek as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[2] == libc::SYS_write as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[3] == libc::SYS_writev as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[4] == libc::SYS_fstat as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[5] == libc::SYS_exit as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[6] == libc::SYS_exit_group as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[7] == libc::SYS_futex as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[8] == libc::SYS_clock_gettime as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[9] == libc::SYS_sched_yield as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[10] == libc::SYS_restart_syscall as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[11] == libc::SYS_sigaltstack as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[12] == libc::SYS_rt_sigaction as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[13] == libc::SYS_rt_sigprocmask as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[14] == libc::SYS_rt_sigreturn as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[15] == libc::SYS_gettimeofday as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[16] == libc::SYS_getpid as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[17] == libc::SYS_gettid as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[18] == libc::SYS_brk as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[19] == libc::SYS_munmap as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[20] == libc::SYS_mremap as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[21] == libc::SYS_mmap as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[22] == libc::SYS_mprotect as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[23] == libc::SYS_madvise as u32);
    assert!(LINUX_AARCH64_ALLOWED_SYSCALLS[24] == libc::SYS_getrandom as u32);
};

/// Builds a classic BPF seccomp **allowlist** filter that:
/// 1. Verifies `seccomp_data.arch == audit_arch` (killing the process on mismatch).
/// 2. On `AUDIT_ARCH_X86_64`, explicitly kills any x32 ABI syscall (`nr & 0x4000_0000 != 0`).
/// 3. Permits ONLY syscall numbers listed in `allowed_syscalls`.
/// 4. Denies every other syscall (including `io_uring`, path mutations, sockets, `kill`,
///    `exec`, and unknown future syscalls) with `EPERM`.
fn build_pdf_worker_seccomp_filter(
    audit_arch: u32,
    allowed_syscalls: &[u32],
) -> Vec<SeccompFilterInsn> {
    assert!(
        !allowed_syscalls.is_empty() && allowed_syscalls.len() <= 200,
        "allowed syscall list must be non-empty and fit within classic BPF 8-bit jump offset"
    );
    assert!(
        allowed_syscalls
            .iter()
            .all(|&nr| (nr & X32_SYSCALL_BIT) == 0),
        "allowed syscall numbers must not carry the x32 ABI bit"
    );

    let extra_x32 = if audit_arch == AUDIT_ARCH_X86_64 {
        2
    } else {
        0
    };
    let mut insns = Vec::with_capacity(allowed_syscalls.len() + 6 + extra_x32);

    // [0] A = seccomp_data.arch (offset 4)
    insns.push(SeccompFilterInsn {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: 4,
    });
    // [1] if A == audit_arch -> [3], else -> [2]
    insns.push(SeccompFilterInsn {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1,
        jf: 0,
        k: audit_arch,
    });
    // [2] kill process on unexpected syscall ABI arch
    insns.push(SeccompFilterInsn {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    });
    // [3] A = seccomp_data.nr (offset 0)
    insns.push(SeccompFilterInsn {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: 0,
    });

    if audit_arch == AUDIT_ARCH_X86_64 {
        // [4] if (A & X32_SYSCALL_BIT) != 0 -> [5] (KILL_PROCESS), else -> [6]
        insns.push(SeccompFilterInsn {
            code: BPF_JMP | BPF_JSET | BPF_K,
            jt: 0,
            jf: 1,
            k: X32_SYSCALL_BIT,
        });
        // [5] kill process on x32 ABI syscall
        insns.push(SeccompFilterInsn {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_KILL_PROCESS,
        });
    }

    let total = allowed_syscalls.len();
    for (idx, &nr) in allowed_syscalls.iter().enumerate() {
        // Jump over remaining comparisons plus the default DENY return directly to ALLOW.
        let jt = (total - idx) as u8;
        insns.push(SeccompFilterInsn {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt,
            jf: 0,
            k: nr,
        });
    }
    // Default DENY with EPERM
    insns.push(SeccompFilterInsn {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ERRNO_EPERM,
    });
    // Explicit ALLOW match target
    insns.push(SeccompFilterInsn {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });
    insns
}

/// Evaluates a classic BPF seccomp filter against `(arch, nr)`.
fn eval_seccomp_bpf(prog: &[SeccompFilterInsn], arch: u32, nr: u32) -> u32 {
    let mut pc = 0usize;
    let mut acc = 0u32;
    while pc < prog.len() {
        let insn = prog[pc];
        match insn.code {
            c if c == (BPF_LD | BPF_W | BPF_ABS) => {
                acc = match insn.k {
                    0 => nr,
                    4 => arch,
                    other => panic!("unexpected seccomp_data offset {other}"),
                };
                pc += 1;
            }
            c if c == (BPF_JMP | BPF_JEQ | BPF_K) => {
                let jump = if acc == insn.k { insn.jt } else { insn.jf };
                pc += 1 + usize::from(jump);
            }
            c if c == (BPF_JMP | BPF_JSET | BPF_K) => {
                let jump = if (acc & insn.k) != 0 {
                    insn.jt
                } else {
                    insn.jf
                };
                pc += 1 + usize::from(jump);
            }
            c if c == (BPF_RET | BPF_K) => return insn.k,
            other => panic!("unexpected BPF opcode 0x{other:x}"),
        }
    }
    panic!("BPF program fell off end without RET");
}

/// Evaluates the production Linux `x86_64` or `aarch64` seccomp-BPF allowlist filter
/// for unit and integration verification on any host OS.
#[doc(hidden)]
pub fn eval_linux_seccomp_allowlist_for_test(filter_arch: u32, input_arch: u32, nr: u32) -> u32 {
    let allowed = match filter_arch {
        AUDIT_ARCH_X86_64 => LINUX_X86_64_ALLOWED_SYSCALLS,
        AUDIT_ARCH_AARCH64 => LINUX_AARCH64_ALLOWED_SYSCALLS,
        other => panic!("unsupported test seccomp arch 0x{other:x}"),
    };
    let prog = build_pdf_worker_seccomp_filter(filter_arch, allowed);
    eval_seccomp_bpf(&prog, input_arch, nr)
}

/// Classifies an errno returned by `prctl(PR_GET_SECCOMP, 0, 0, 0, 0)` prior to filter install.
/// Linux returns `EINVAL` when `CONFIG_SECCOMP` is disabled or when an ISA translator (such as
/// Rosetta for Linux running `x86_64` binaries on an `aarch64` kernel) refuses seccomp on the
/// translated ABI, and `ENOSYS` when blocked by policy; both degrade cleanly to `DegradedEnosys`
/// matching `probe_pdf_worker_sandbox_status`. All other errnos fail closed.
#[doc(hidden)]
pub fn classify_pr_get_seccomp_errno(errno: i32) -> Result<PdfSandboxPosture> {
    if matches!(errno, libc::EINVAL | libc::ENOSYS) {
        Ok(PdfSandboxPosture::DegradedEnosys)
    } else {
        bail!(
            "prctl(PR_GET_SECCOMP) failed closed: {}",
            std::io::Error::from_raw_os_error(errno)
        );
    }
}

/// Classifies an errno returned by `seccomp(SECCOMP_SET_MODE_FILTER, ...)`.
/// `ENOSYS` degrades cleanly to `DegradedEnosys`; `EINVAL` and all other errors fail closed.
#[doc(hidden)]
pub fn classify_seccomp_install_errno(errno: i32) -> Result<PdfSandboxPosture> {
    if errno == libc::ENOSYS {
        Ok(PdfSandboxPosture::DegradedEnosys)
    } else {
        bail!(
            "seccomp(SECCOMP_SET_MODE_FILTER) failed closed: {}",
            std::io::Error::from_raw_os_error(errno)
        );
    }
}

/// Pre-warms lazy in-memory state (hyphenation tables, HashMap `RandomState` seed, and stdout
/// lock) before sealing the worker against syscalls/FDs. The embedded CMap bundle stays packed:
/// few PDFs need it, and unpacking it later only allocates memory.
fn prewarm_pdf_worker_state() {
    let _ = hypher::hyphenate("hyphenation", hypher::Lang::English).count();
    let _ = std::collections::hash_map::RandomState::new();
    drop(std::io::stdout().lock());
}

/// Layer 1 (step A): changes working directory to `/` and closes `stdin` (fd 0) plus all
/// inherited file descriptors `> 2`, leaving only `stdout` (1) and `stderr` (2).
#[cfg(unix)]
fn close_non_stdio_fds_and_chdir_root() -> Result<()> {
    if unsafe { libc::chdir(c"/".as_ptr()) } != 0 {
        bail!("chdir(\"/\") failed: {}", std::io::Error::last_os_error());
    }

    #[cfg(target_os = "macos")]
    const FD_DIR: &str = "/dev/fd";
    #[cfg(target_os = "linux")]
    const FD_DIR: &str = "/proc/self/fd";

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let open_fds: Option<Vec<libc::c_int>> = std::fs::read_dir(FD_DIR).ok().map(|entries| {
        entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().to_str()?.parse::<libc::c_int>().ok())
            .filter(|&fd| fd > 2)
            .collect()
    });
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let open_fds: Option<Vec<libc::c_int>> = None;

    unsafe {
        let _ = libc::close(0);
    }

    if let Some(fds) = open_fds {
        for fd in fds {
            unsafe {
                let _ = libc::close(fd);
            }
        }
    } else {
        let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
        let max_fd = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0 {
            lim.rlim_cur.min(4096) as libc::c_int
        } else {
            1024
        };
        for fd in 3..max_fd {
            unsafe {
                let _ = libc::close(fd);
            }
        }
    }
    Ok(())
}

/// Layer 1 (step B): clamps `RLIMIT_CORE`, `RLIMIT_FSIZE`, `RLIMIT_NOFILE`, and `RLIMIT_NPROC`
/// to `0` so the worker cannot dump core, grow regular files, allocate new FDs/sockets, or
/// spawn child processes.
#[cfg(unix)]
fn apply_zero_posix_rlimits() -> Result<()> {
    let zero = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    for (name, resource) in [
        ("RLIMIT_CORE", libc::RLIMIT_CORE),
        ("RLIMIT_FSIZE", libc::RLIMIT_FSIZE),
        ("RLIMIT_NOFILE", libc::RLIMIT_NOFILE),
        ("RLIMIT_NPROC", libc::RLIMIT_NPROC),
    ] {
        if unsafe { libc::setrlimit(resource, &zero) } != 0 {
            bail!(
                "setrlimit({name}, 0) failed: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
const SANDBOX_NAMED: u64 = 0x0001;

#[cfg(target_os = "macos")]
type SandboxInitFn =
    unsafe extern "C" fn(*const libc::c_char, u64, *mut *mut libc::c_char) -> libc::c_int;

#[cfg(target_os = "macos")]
type SandboxFreeErrorFn = unsafe extern "C" fn(*mut libc::c_char);

#[cfg(target_os = "macos")]
type SandboxCheckFn =
    unsafe extern "C" fn(libc::pid_t, *const libc::c_char, libc::c_int) -> libc::c_int;

#[cfg(target_os = "macos")]
fn resolve_macos_sandbox_fns() -> Option<(SandboxInitFn, SandboxFreeErrorFn, *const libc::c_char)> {
    unsafe {
        let init_sym = libc::dlsym(libc::RTLD_DEFAULT, c"sandbox_init".as_ptr());
        let free_sym = libc::dlsym(libc::RTLD_DEFAULT, c"sandbox_free_error".as_ptr());
        if init_sym.is_null() || free_sym.is_null() {
            return None;
        }
        // `kSBXProfilePureComputation` in libSystem is a `const char[]` array ("pure-computation"),
        // not a `const char*`, so the symbol address itself is the NUL-terminated profile name.
        let profile_sym = libc::dlsym(libc::RTLD_DEFAULT, c"kSBXProfilePureComputation".as_ptr());
        let profile_ptr = if profile_sym.is_null() {
            c"pure-computation".as_ptr()
        } else {
            profile_sym.cast::<libc::c_char>()
        };
        Some((
            std::mem::transmute::<*mut libc::c_void, SandboxInitFn>(init_sym),
            std::mem::transmute::<*mut libc::c_void, SandboxFreeErrorFn>(free_sym),
            profile_ptr,
        ))
    }
}

#[cfg(target_os = "macos")]
fn is_already_macos_sandboxed() -> bool {
    unsafe {
        let sym = libc::dlsym(libc::RTLD_DEFAULT, c"sandbox_check".as_ptr());
        if sym.is_null() {
            return false;
        }
        let check = std::mem::transmute::<*mut libc::c_void, SandboxCheckFn>(sym);
        check(libc::getpid(), std::ptr::null(), 0) == 1
    }
}

/// macOS Layer 2: applies Apple's built-in `kSBXProfilePureComputation` Seatbelt MAC profile
/// via runtime `dlsym` lookup (zero C glue, zero `-sys` crates, graceful fallback to Layer 1
/// `rlimit-only` if already inside an outer macOS sandbox or if a future OS removes the symbol).
#[cfg(target_os = "macos")]
fn apply_macos_seatbelt_sandbox() -> Result<PdfSandboxPosture> {
    let Some((sandbox_init, sandbox_free_error, profile_ptr)) = resolve_macos_sandbox_fns() else {
        return Ok(PdfSandboxPosture::RlimitOnly);
    };
    let mut errbuf: *mut libc::c_char = std::ptr::null_mut();
    let rc = unsafe { sandbox_init(profile_ptr, SANDBOX_NAMED, &mut errbuf) };
    if !errbuf.is_null() {
        unsafe {
            sandbox_free_error(errbuf);
        }
    }
    if rc == 0 {
        Ok(PdfSandboxPosture::Seatbelt)
    } else {
        Ok(PdfSandboxPosture::RlimitOnly)
    }
}

/// Linux Layer 2 (`x86_64`/`aarch64`): installs `PR_SET_NO_NEW_PRIVS` and a tight allowlist
/// `seccomp-BPF` filter via `seccomp(SECCOMP_SET_MODE_FILTER, 0, &prog)`.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn apply_linux_seccomp_allowlist() -> Result<PdfSandboxPosture> {
    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SeccompFilterInsn,
    }

    const SECCOMP_SET_MODE_FILTER: usize = 1;

    #[cfg(target_arch = "x86_64")]
    let (audit_arch, allowed) = (AUDIT_ARCH_X86_64, LINUX_X86_64_ALLOWED_SYSCALLS);
    #[cfg(target_arch = "aarch64")]
    let (audit_arch, allowed) = (AUDIT_ARCH_AARCH64, LINUX_AARCH64_ALLOWED_SYSCALLS);

    let filter = build_pdf_worker_seccomp_filter(audit_arch, allowed);
    let prog = SockFprog {
        len: u16::try_from(filter.len()).context("seccomp filter length overflow")?,
        filter: filter.as_ptr(),
    };

    unsafe {
        if libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) < 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(code) => classify_pr_get_seccomp_errno(code),
                None => bail!("prctl(PR_GET_SECCOMP) failed closed: {err}"),
            };
        }
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOSYS) => Ok(PdfSandboxPosture::DegradedEnosys),
                _ => bail!("prctl(PR_SET_NO_NEW_PRIVS) failed closed: {err}"),
            };
        }
        if libc::syscall(
            libc::SYS_seccomp,
            SECCOMP_SET_MODE_FILTER,
            0usize,
            &prog as *const SockFprog,
        ) != 0
        {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(code) => classify_seccomp_install_errno(code),
                None => bail!("seccomp(SECCOMP_SET_MODE_FILTER) failed closed: {err}"),
            };
        }
    }
    Ok(PdfSandboxPosture::SeccompAllowlist)
}

/// Applies post-stdin isolation inside the PDF worker process before untrusted PDF bytes
/// are parsed, returning the actual active isolation posture.
fn apply_worker_post_stdin_sandbox() -> Result<PdfSandboxPosture> {
    prewarm_pdf_worker_state();

    #[cfg(target_os = "macos")]
    {
        close_non_stdio_fds_and_chdir_root()?;
        // Apply Seatbelt MAC before lowering RLIMIT_NOFILE=0 so older macOS versions that
        // inspect profile resources during `sandbox_init` are never blocked by FD exhaustion.
        let posture = apply_macos_seatbelt_sandbox()?;
        apply_zero_posix_rlimits()?;
        Ok(posture)
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        close_non_stdio_fds_and_chdir_root()?;
        // Clamp POSIX rlimits before installing the seccomp allowlist so `setrlimit` does
        // not need to be permitted post-lockdown.
        apply_zero_posix_rlimits()?;
        apply_linux_seccomp_allowlist()
    }

    #[cfg(all(
        unix,
        not(target_os = "macos"),
        not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))
    ))]
    {
        close_non_stdio_fds_and_chdir_root()?;
        apply_zero_posix_rlimits()?;
        Ok(PdfSandboxPosture::RlimitOnly)
    }

    #[cfg(not(unix))]
    {
        Ok(PdfSandboxPosture::RlimitOnly)
    }
}

/// Read-only probe reporting the actual PDF worker isolation posture that will be active on
/// this host without mutating the calling process's sandbox or resource limits.
pub fn probe_pdf_worker_sandbox_status() -> PdfSandboxStatus {
    #[cfg(target_os = "macos")]
    {
        if resolve_macos_sandbox_fns().is_none() {
            return PdfSandboxStatus {
                posture: PdfSandboxPosture::RlimitOnly,
                kernel_enforced: false,
                rlimits_enforced: true,
                detail: "macOS sandbox_init symbol unavailable; Layer 1 POSIX containment (chdir /, FD closure, zero rlimits) active; Mach IPC unrestricted".to_string(),
            };
        }
        if is_already_macos_sandboxed() {
            return PdfSandboxStatus {
                posture: PdfSandboxPosture::RlimitOnly,
                kernel_enforced: false,
                rlimits_enforced: true,
                detail: "outer macOS sandbox already active (nested sandbox_init unavailable); Layer 1 POSIX containment (chdir /, FD closure, zero rlimits) active".to_string(),
            };
        }
        PdfSandboxStatus {
            posture: PdfSandboxPosture::Seatbelt,
            kernel_enforced: true,
            rlimits_enforced: true,
            detail: "macOS post-stdin Seatbelt MAC (kSBXProfilePureComputation) + Layer 1 POSIX containment (chdir /, FD closure, zero rlimits)".to_string(),
        }
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        const SECCOMP_SET_MODE_FILTER: usize = 1;
        let pr = unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) };
        if pr < 0 {
            return PdfSandboxStatus {
                posture: PdfSandboxPosture::DegradedEnosys,
                kernel_enforced: false,
                rlimits_enforced: true,
                detail: "Linux kernel or runtime lacks seccomp support (PR_GET_SECCOMP unavailable); degraded to Layer 1 POSIX containment (chdir /, FD closure, zero rlimits)".to_string(),
            };
        }
        // Non-mutating probe with a NULL filter pointer: returns EACCES/EFAULT when
        // seccomp(2) is wired up, or ENOSYS when disabled/blocked by the kernel/container.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                SECCOMP_SET_MODE_FILTER,
                0usize,
                std::ptr::null::<libc::c_void>(),
            )
        };
        let errno = std::io::Error::last_os_error().raw_os_error();
        if rc != 0 && errno == Some(libc::ENOSYS) {
            return PdfSandboxStatus {
                posture: PdfSandboxPosture::DegradedEnosys,
                kernel_enforced: false,
                rlimits_enforced: true,
                detail: "Linux seccomp(2) returned ENOSYS; degraded to Layer 1 POSIX containment (chdir /, FD closure, zero rlimits)".to_string(),
            };
        }
        PdfSandboxStatus {
            posture: PdfSandboxPosture::SeccompAllowlist,
            kernel_enforced: true,
            rlimits_enforced: true,
            detail: "Linux post-stdin seccomp-BPF allowlist (no_new_privs, x32 kill, EINVAL fail-closed) + Layer 1 POSIX containment".to_string(),
        }
    }

    #[cfg(all(
        unix,
        not(target_os = "macos"),
        not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))
    ))]
    {
        PdfSandboxStatus {
            posture: PdfSandboxPosture::RlimitOnly,
            kernel_enforced: false,
            rlimits_enforced: true,
            detail: "Layer 1 POSIX containment only (chdir /, FD closure, zero rlimits)"
                .to_string(),
        }
    }

    #[cfg(not(unix))]
    {
        PdfSandboxStatus {
            posture: PdfSandboxPosture::RlimitOnly,
            kernel_enforced: false,
            rlimits_enforced: false,
            detail: "non-Unix target without OS worker sandbox".to_string(),
        }
    }
}

/// Test-only hook exercising Layer 1 POSIX resource containment independently of Layer 2 MAC/seccomp.
#[cfg(unix)]
#[doc(hidden)]
pub fn test_apply_posix_layer1_only() -> Result<()> {
    prewarm_pdf_worker_state();
    close_non_stdio_fds_and_chdir_root()?;
    apply_zero_posix_rlimits()
}

/// Test-only hook exercising macOS Layer 2 Seatbelt MAC independently (with `RLIMIT_NOFILE` still raised).
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub fn test_apply_macos_seatbelt_only() -> Result<PdfSandboxPosture> {
    prewarm_pdf_worker_state();
    apply_macos_seatbelt_sandbox()
}

/// Test-only hook exercising Linux Layer 2 allowlist seccomp-BPF independently (with `RLIMIT_NOFILE` still raised).
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[doc(hidden)]
pub fn test_apply_linux_seccomp_only() -> Result<PdfSandboxPosture> {
    prewarm_pdf_worker_state();
    apply_linux_seccomp_allowlist()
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
    let resp = extract_pdf_in_worker(&req, bytes.to_vec());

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

    // 4. Encrypted PDFs must fail closed with `PdfWorkerError::Encrypted` and empty content.
    if matches!(
        hayro_syntax::Pdf::new_with_password(
            Arc::new(bytes.to_vec()),
            "\x01__pleb_reject_encrypted_pdf__",
        ),
        Err(hayro_syntax::LoadPdfError::Decryption(_))
    ) {
        assert!(
            !resp.meta.ok
                && resp.meta.error == Some(PdfWorkerError::Encrypted)
                && resp.content.is_empty(),
            "encrypted PDF must fail closed with PdfWorkerError::Encrypted, got {:?}",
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
            title: None,
            ok: false,
            error: Some(err),
            page_count: 0,
            inspected_pages: 0,
            extracted_text_chars: 0,
            truncated: false,
            has_incomplete_pages: false,
            outcome: None,
            warning_kind: None,
            page_starts: Vec::new(),
            sandbox_posture: None,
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
    let pages_to_inspect = page_count.min(max_pages);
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
    let mut page_starts = Vec::new();

    let extras = doc.extract_document_extras(pages_to_inspect);
    let has_unresolved_annotations = extras.has_unresolved_annotations;

    let mut inspected_pages = 0usize;
    doc.learn_margins(pages_to_inspect);
    for page_idx in 0..pages_to_inspect {
        inspected_pages += 1;
        let (mut page_text, heading, suppressed_invisible) =
            match doc.extract_page_checked(page_idx, is_md) {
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
        title = title.or(heading);
        if req.strip_concealed_unicode {
            super::strip_concealed_unicode(&mut page_text);
        }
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
        let trimmed = page_text.trim();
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

    let all_pages_inspected = page_count <= max_pages && !truncated && failed_pages == 0;
    let outcome = if extracted_text_chars > 0 {
        if warning_kind.is_none() && page_count > max_pages {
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
        if page_count > max_pages {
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
    let content = out.trim_end().to_owned();
    page_starts.retain(|&(_, start)| start < content.len());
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
                || has_suppressed_invisible_text,
            outcome: Some(outcome),
            warning_kind,
            page_starts,
            sandbox_posture: None,
        },
        content,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                sandbox_posture: None,
            },
            content: String::new(),
        };
        let image_only = finalize_pdf_worker_response(image_only_resp, &find_opts, false);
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
                    sandbox_posture: None,
                },
                content: "## Page 1\n\nPage one text.".into(),
            },
            &find_opts,
            false,
        );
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
                    sandbox_posture: None,
                },
                content: "## Page 1\n\nPage one text.".into(),
            },
            &focus_opts,
            false,
        );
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
                    sandbox_posture: None,
                },
                content: "## Page 1\n\nPage one text.".into(),
            },
            &find_opts,
            false,
        );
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
        let mixed_real = finalize_pdf_worker_response(worker_resp, &find_opts, false);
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
    fn seccomp_bpf_allowlist_enforces_arch_x32_kill_and_default_deny() {
        // 1. x86_64 allowlist filter.
        let x86_prog =
            build_pdf_worker_seccomp_filter(AUDIT_ARCH_X86_64, LINUX_X86_64_ALLOWED_SYSCALLS);
        // Wrong ABI architectures are killed immediately.
        assert_eq!(
            eval_seccomp_bpf(&x86_prog, 0x4000_0003, 1),
            SECCOMP_RET_KILL_PROCESS
        );
        assert_eq!(
            eval_seccomp_bpf(&x86_prog, AUDIT_ARCH_AARCH64, 64),
            SECCOMP_RET_KILL_PROCESS
        );
        // x32-bit syscalls (including x32 bit OR'd with otherwise allowed nrs) are killed.
        for nr in [0u32, 1, 9, 12, 59, 231, 257, 425] {
            assert_eq!(
                eval_seccomp_bpf(&x86_prog, AUDIT_ARCH_X86_64, X32_SYSCALL_BIT | nr),
                SECCOMP_RET_KILL_PROCESS,
                "x32 syscall 0x{:x} must be killed",
                X32_SYSCALL_BIT | nr
            );
        }
        // Dangerous and unknown syscalls return EPERM by construction.
        let x86_denied: &[(&str, u32)] = &[
            ("read", 0),
            ("open", 2),
            ("stat", 4),
            ("socket", 41),
            ("connect", 42),
            ("clone", 56),
            ("fork", 57),
            ("vfork", 58),
            ("execve", 59),
            ("kill", 62),
            ("truncate", 76),
            ("rename", 82),
            ("mkdir", 83),
            ("rmdir", 84),
            ("creat", 85),
            ("unlink", 87),
            ("ptrace", 101),
            ("setxattr", 188),
            ("lsetxattr", 189),
            ("fsetxattr", 190),
            ("tkill", 200),
            ("tgkill", 234),
            ("openat", 257),
            ("mknodat", 259),
            ("fchownat", 260),
            ("newfstatat", 262),
            ("fchmodat", 268),
            ("utimensat", 280),
            ("execveat", 322),
            ("statx", 332),
            ("io_uring_setup", 425),
            ("io_uring_enter", 426),
            ("io_uring_register", 427),
            ("clone3", 435),
            ("openat2", 437),
            ("unknown_future_999", 999),
        ];
        for &(name, nr) in x86_denied {
            assert_eq!(
                eval_seccomp_bpf(&x86_prog, AUDIT_ARCH_X86_64, nr),
                SECCOMP_RET_ERRNO_EPERM,
                "x86_64 syscall {name} ({nr}) must return EPERM"
            );
        }
        // Every allowed runtime syscall passes.
        for &nr in LINUX_X86_64_ALLOWED_SYSCALLS {
            assert_eq!(
                eval_seccomp_bpf(&x86_prog, AUDIT_ARCH_X86_64, nr),
                SECCOMP_RET_ALLOW,
                "x86_64 allowed syscall {nr} must pass"
            );
        }

        // 2. aarch64 allowlist filter.
        let arm_prog =
            build_pdf_worker_seccomp_filter(AUDIT_ARCH_AARCH64, LINUX_AARCH64_ALLOWED_SYSCALLS);
        assert_eq!(
            eval_seccomp_bpf(&arm_prog, AUDIT_ARCH_X86_64, 1),
            SECCOMP_RET_KILL_PROCESS
        );
        let arm_denied: &[(&str, u32)] = &[
            ("setxattr", 5),
            ("mknodat", 33),
            ("truncate", 45),
            ("fchmodat", 53),
            ("fchownat", 54),
            ("openat", 56),
            ("read", 63),
            ("newfstatat", 79),
            ("utimensat", 88),
            ("ptrace", 117),
            ("kill", 129),
            ("tkill", 130),
            ("tgkill", 131),
            ("socket", 198),
            ("connect", 203),
            ("clone", 220),
            ("execve", 221),
            ("execveat", 281),
            ("io_uring_setup", 425),
            ("io_uring_enter", 426),
            ("clone3", 435),
            ("openat2", 437),
            ("unknown_future_999", 999),
        ];
        for &(name, nr) in arm_denied {
            assert_eq!(
                eval_seccomp_bpf(&arm_prog, AUDIT_ARCH_AARCH64, nr),
                SECCOMP_RET_ERRNO_EPERM,
                "aarch64 syscall {name} ({nr}) must return EPERM"
            );
        }
        for &nr in LINUX_AARCH64_ALLOWED_SYSCALLS {
            assert_eq!(
                eval_seccomp_bpf(&arm_prog, AUDIT_ARCH_AARCH64, nr),
                SECCOMP_RET_ALLOW,
                "aarch64 allowed syscall {nr} must pass"
            );
        }
    }

    #[test]
    fn seccomp_install_errno_fails_closed_on_einval_and_degrades_only_on_enosys() {
        assert_eq!(
            classify_seccomp_install_errno(libc::ENOSYS).unwrap(),
            PdfSandboxPosture::DegradedEnosys
        );
        for fatal in [libc::EINVAL, libc::EFAULT, libc::EACCES, libc::EPERM] {
            assert!(
                classify_seccomp_install_errno(fatal).is_err(),
                "errno {fatal} must fail closed"
            );
        }
    }

    #[test]
    fn pr_get_seccomp_errno_degrades_on_einval_or_enosys_and_fails_closed_otherwise() {
        for unavailable in [libc::EINVAL, libc::ENOSYS] {
            assert_eq!(
                classify_pr_get_seccomp_errno(unavailable).unwrap(),
                PdfSandboxPosture::DegradedEnosys
            );
        }
        for fatal in [libc::EPERM, libc::EACCES, libc::EFAULT] {
            assert!(
                classify_pr_get_seccomp_errno(fatal).is_err(),
                "PR_GET_SECCOMP errno {fatal} must fail closed"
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
        let find = crate::extract::focus::apply_find(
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

        // Text format renders bracketed headings.
        let txt_req = PdfWorkerRequestHeader {
            format: PdfWorkerFormat::Text,
            ..md_req
        };
        let txt_resp = extract_pdf_in_worker(&txt_req, pdf);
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
        let finalized = finalize_pdf_worker_response(resp, &find_opts, false);
        let fr = finalized.document.find_result.as_ref().unwrap();
        assert!(!fr.complete && !fr.certified_absent);
    }
}
