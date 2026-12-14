use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use pleb::arguments::{ArgumentError, Surface};
use pleb::auth;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::daemon::DaemonStatusJson;
use pleb::extract::InDomRescue;
use pleb::fetch::{self, BatchItemResult, FetchError, FetchOptions};
use pleb::policy::{ResourcePolicy, ToolPolicy};
use pleb::schema::{contract_catalog, SchemaOperation};
use pleb::search::SearchProviderStatus;
use pleb::transport::{cdp, cef};
use serde::Serialize;

use crate::skill_setup_command::SkillStatusEntry;

#[derive(Debug)]
pub(crate) struct CliError {
    pub(crate) message: String,
    pub(crate) kind: &'static str,
    pub(crate) hint: Option<&'static str>,
    pub(crate) block_reason: Option<pleb::policy::BlockReason>,
    pub(crate) exit_code: u8,
}

impl CliError {
    pub(crate) fn invalid_input(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: "invalid_input",
            hint: None,
            block_reason: None,
            exit_code: 6,
        }
    }

    pub(crate) fn invalid_argument(error: ArgumentError, surface: Surface) -> Self {
        Self::invalid_input(error.render(surface))
    }

    pub(crate) const AUTH_LOGIN_WALL_HINT: &'static str =
        "Session cookies expired or rejected; refresh --storage-state or --cookie-header.";

    pub(crate) fn from_fetch(err: FetchError) -> Self {
        Self::from_fetch_with_auth(err, false)
    }

    pub(crate) fn from_fetch_with_auth(err: FetchError, authenticated: bool) -> Self {
        let block_reason = err.block_reason();
        let hint = if authenticated && block_reason == Some(pleb::policy::BlockReason::LoginWall) {
            Some(Self::AUTH_LOGIN_WALL_HINT)
        } else {
            match &err {
                FetchError::HttpError { status: 404, .. } => crate::fetch::fetch_error_hint(&err),
                FetchError::UnsupportedContentType { .. } => Some(
                    "Use --stage to save this asset or --raw -o <path> to download the response.",
                ),
                _ => None,
            }
        };
        Self {
            hint,
            kind: err.kind(),
            block_reason,
            exit_code: err.exit_code().clamp(1, 255) as u8,
            message: err.to_string(),
        }
    }

    pub(crate) fn runtime(kind: &'static str, err: impl std::fmt::Display) -> Self {
        Self {
            message: err.to_string(),
            kind,
            hint: None,
            block_reason: None,
            exit_code: 1,
        }
    }

    pub(crate) fn response_too_large(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: "response_too_large",
            hint: None,
            block_reason: None,
            exit_code: 8,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ExtractOutput<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) url: Option<&'a str>,
    pub(crate) content_type: &'a str,
    pub(crate) title: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) author: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) published_date: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) content: Option<&'a str>,
    pub(crate) content_bytes: usize,
    pub(crate) content_outcome: fetch::ContentOutcome,
    pub(crate) acquired_sha256: &'a str,
    pub(crate) truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) next_offset: Option<usize>,
    pub(crate) timing_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) warning: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) focus_outcome: Option<pleb::extract::FocusOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) find_result: Option<&'a pleb::extract::FindResult>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub(crate) resources: &'a [pleb::extract::ResourceDescriptor],
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub(crate) sections: &'a [pleb::extract::SectionMatch],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub(crate) tools: &'a [pleb::extract::WebMcpToolDescriptor],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub(crate) ui_gates: &'a [pleb::extract::UiGateDescriptor],
}

#[derive(Serialize)]
pub(crate) struct CdpStatusJson {
    configured: bool,
    url: Option<String>,
    prefer_cdp: bool,
    proxy_blocked: bool,
    access: auth::CdpAccessStatus,
    status_error: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct StatusJson {
    pub(crate) version: &'static str,
    pub(crate) cronet_enabled: bool,
    pub(crate) cef_renderer: cef::RendererStatus,
    pub(crate) cdp_renderer: CdpStatusJson,
    pub(crate) daemon: DaemonStatusJson,
    pub(crate) state_dir: String,
    pub(crate) page_cache: pleb::policy::PageCacheStats,
    pub(crate) search_providers: BTreeMap<String, SearchProviderStatus>,
    pub(crate) search_onboarding: pleb::search::SearchOnboarding,
    pub(crate) agent_identity: auth::AgentIdentityStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) skills: Vec<SkillStatusEntry>,
}

pub(crate) fn write_contract_catalog(
    mut writer: impl Write,
    operation: SchemaOperation,
) -> Result<(), CliError> {
    serde_json::to_writer_pretty(&mut writer, &contract_catalog(operation))
        .map_err(|err| CliError::runtime("io_error", err))?;
    writer
        .write_all(b"\n")
        .and_then(|()| writer.flush())
        .map_err(|err| CliError::runtime("io_error", err))
}

pub(crate) fn print_json<T: Serialize>(value: &T) -> Result<(), CliError> {
    let encoded =
        serde_json::to_string(value).map_err(|e| CliError::runtime("serialization_error", e))?;
    println!("{encoded}");
    Ok(())
}

pub(crate) fn print_daemon_status(status: &DaemonStatusJson) {
    if !status.supported {
        println!("Transport daemon: unsupported on this OS");
    } else if status.running {
        println!(
            "Transport daemon: running (pid {}, {} active, {} slot(s), {} CEF warm)",
            status.pid.unwrap_or(0),
            status.active_requests,
            status.cronet_slots,
            status.cef_renderers_alive
        );
    } else {
        println!("Transport daemon: stopped");
    }
}

pub(crate) fn build_cdp_status(
    config: &RuntimeConfig,
    access: auth::CdpAccessStatus,
) -> CdpStatusJson {
    let configured = config.cdp_url.is_some();
    let url = config
        .cdp_url
        .as_deref()
        .map(cdp::sanitize_cdp_url_for_display);
    let proxy_blocked = configured && config.proxy.is_active();
    let status_error = if let Some(raw) = config.cdp_url.as_deref() {
        if let Err(err) = cdp::validate_cdp_url(raw) {
            Some(err.to_string())
        } else if config.proxy.is_active() {
            Some("CDP renderer disabled while --proxy / PLEB_PROXY is active".to_string())
        } else {
            access.status_error.clone()
        }
    } else {
        access.status_error.clone()
    };
    CdpStatusJson {
        configured,
        url,
        prefer_cdp: config.prefer_cdp,
        proxy_blocked,
        access,
        status_error,
    }
}

pub(crate) fn print_cdp_status(status: &CdpStatusJson) {
    if !status.configured {
        println!("CDP renderer: not configured");
    } else {
        let mut line = format!(
            "CDP renderer: {} (prefer_cdp: {})",
            status.url.as_deref().unwrap_or("[invalid-cdp-url]"),
            status.prefer_cdp
        );
        if status.proxy_blocked {
            line.push_str(" [blocked by proxy]");
        }
        if status.access.configured {
            if let Some(ref host) = status.access.access_host {
                line.push_str(&format!(" | access_host: {host}"));
            }
        }
        if let Some(ref err) = status.status_error {
            line.push_str(&format!(" | error: {err}"));
        }
        println!("{line}");
    }
}

pub(crate) fn read_bounded_stdin(read_limit: usize) -> Result<Vec<u8>, CliError> {
    if std::io::stdin().is_terminal() {
        return Err(CliError::invalid_input(
            "no input provided on stdin; pipe content or pass a file path",
        ));
    }
    let mut buf = Vec::new();
    std::io::stdin()
        .lock()
        .take(read_limit as u64)
        .read_to_end(&mut buf)
        .map_err(|e| CliError::runtime("io_error", e))?;
    Ok(buf)
}

pub(crate) fn write_file_atomic(dest: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;
    if let Err(err) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);
    if let Err(err) = std::fs::rename(&tmp_path, dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

const MAX_BATCH_STDIN_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn read_bounded_batch_stdin() -> Result<Vec<String>, CliError> {
    let mut raw = Vec::new();
    std::io::stdin()
        .take(MAX_BATCH_STDIN_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| CliError::runtime("io_error", e))?;
    if raw.len() > MAX_BATCH_STDIN_BYTES {
        return Err(CliError::invalid_input(format!(
            "batch stdin exceeds {MAX_BATCH_STDIN_BYTES} byte limit"
        )));
    }
    let text = String::from_utf8(raw)
        .map_err(|_| CliError::invalid_input("batch stdin must be valid UTF-8"))?;
    let parsed = fetch::parse_batch_stdin(&text);
    if parsed.is_empty() {
        return Err(CliError::invalid_input("no URLs provided on stdin"));
    }
    Ok(parsed)
}

pub(crate) fn read_bounded_auth_batch_stdin() -> Result<Vec<String>, CliError> {
    use pleb::auth::storage_state::{MAX_AUTH_BATCH_BYTES, MAX_AUTH_BATCH_URLS};
    let mut raw = Vec::new();
    std::io::stdin()
        .take(MAX_AUTH_BATCH_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| CliError::runtime("io_error", e))?;
    if raw.len() > MAX_AUTH_BATCH_BYTES {
        return Err(CliError::invalid_input(format!(
            "authenticated batch stdin exceeds {MAX_AUTH_BATCH_BYTES} byte limit"
        )));
    }
    let text = String::from_utf8(raw)
        .map_err(|_| CliError::invalid_input("authenticated batch stdin must be valid UTF-8"))?;
    let parsed = fetch::parse_batch_stdin(&text);
    if parsed.is_empty() {
        return Err(CliError::invalid_input("no URLs provided on stdin"));
    }
    if parsed.len() > MAX_AUTH_BATCH_URLS {
        return Err(CliError::invalid_input(format!(
            "authenticated batch URL count ({}) exceeds limit of {MAX_AUTH_BATCH_URLS}",
            parsed.len()
        )));
    }
    Ok(parsed)
}

pub(crate) fn preflight_authenticated_context(
    config: RuntimeConfig,
    jar_source: &pleb::auth::storage_state::JarSource,
    cookie_domain: &str,
    target_urls: &[String],
    use_cdp: bool,
    output_dir: Option<PathBuf>,
) -> Result<RuntimeContext, CliError> {
    use pleb::auth::storage_state::{now_unix_secs, CookieDomainPin, JarSource, PinnedCookieJar};

    let pin = CookieDomainPin::parse(cookie_domain)
        .map_err(|e| CliError::invalid_input(e.to_string()))?;

    let mut validated_origins = Vec::with_capacity(target_urls.len());
    for raw in target_urls {
        let origin = pin
            .validate_target_url_str(raw)
            .map_err(|e| CliError::invalid_input(e.to_string()))?;
        validated_origins.push(origin);
    }

    let jar = match jar_source {
        JarSource::Path(path) => PinnedCookieJar::from_path(path, pin),
        JarSource::Stdin => PinnedCookieJar::from_reader(std::io::stdin().lock(), pin),
        JarSource::CookieHeaderStdin => {
            if std::io::stdin().is_terminal() {
                return Err(CliError::invalid_input(
                    "--cookie-header - requires piped stdin (refusing interactive terminal)",
                ));
            }
            PinnedCookieJar::from_cookie_header_reader(std::io::stdin().lock(), pin)
        }
    }
    .map_err(|e| CliError::invalid_input(e.to_string()))?;

    let now = now_unix_secs();
    if use_cdp {
        for origin in &validated_origins {
            jar.ensure_usable_for_cdp(origin, now)
                .map_err(|e| CliError::invalid_input(e.to_string()))?;
        }
    } else {
        jar.ensure_usable_for_http(now)
            .map_err(|e| CliError::invalid_input(e.to_string()))?;
    }

    // Validate/create private --output-dir ONLY after storage state and usable
    // credential checks pass, so rejected invocations never modify directory modes.
    if let Some(ref out_dir) = output_dir {
        #[cfg(not(unix))]
        {
            let _ = out_dir;
            return Err(CliError::invalid_input(
                "private authenticated --output-dir staging is not yet supported on this platform",
            ));
        }
        #[cfg(unix)]
        pleb::context::ensure_private_dir(out_dir)
            .map_err(|e| CliError::invalid_input(format!("invalid --output-dir: {e}")))?;
    }

    RuntimeContext::new_authenticated(config, jar, output_dir)
        .map_err(|e| CliError::runtime("context_error", e))
}

pub(crate) fn batch_jsonl_stdout() -> std::io::Result<impl Write> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        // The standard stdout wrapper silently discards EBADF.
        let descriptor = std::io::stdout().as_fd().try_clone_to_owned()?;
        Ok(std::io::BufWriter::new(std::fs::File::from(descriptor)))
    }
    #[cfg(not(unix))]
    Ok(std::io::stdout())
}

pub(crate) const BATCH_BYTES: usize = 32 * 1024;

// Budget the encoded record, including escaping, optional metadata and LF.
pub(crate) fn bounded_jsonl(
    index: usize,
    item: &BatchItemResult,
    limit: usize,
    markdown: bool,
) -> std::io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(item)?;
    if bytes.len() >= limit {
        if let BatchItemResult::Success(original) = item {
            let mut row = original.clone();
            // Measure the real serialized size. Reproject from the original
            // prefix so every probe has a balanced fence and accurate metadata.
            let mut low = 0;
            let mut high = row.content_bytes;
            if original.content.is_some() {
                while low < high {
                    let mid = low + (high - low) / 2;
                    row.content.clone_from(&original.content);
                    row.sections.clone_from(&original.sections);
                    row.limit_content(mid, markdown);
                    let candidate = serde_json::to_vec(&row)?;
                    if candidate.len() < limit {
                        bytes = candidate;
                        low = mid + 1;
                    } else {
                        high = mid;
                    }
                }
            }
        }
        if bytes.len() >= limit {
            let (url, kind) = match item {
                BatchItemResult::Success(s) => (&s.url, None),
                BatchItemResult::Failure(f) => (&f.url, Some(&f.kind)),
            };
            let mut omission = serde_json::json!({"index":index,"omitted":true});
            if let Some(kind) = kind {
                omission["kind"] = serde_json::json!(kind);
            }
            bytes = serde_json::to_vec(&omission)?;
            omission["ok"] = serde_json::json!(kind.is_none());
            omission["truncated"] = serde_json::json!(true);
            for include_url in [false, true] {
                if include_url {
                    omission["url"] = serde_json::json!(url);
                }
                let candidate = serde_json::to_vec(&omission)?;
                if candidate.len() >= limit {
                    break;
                }
                bytes = candidate;
            }
        }
    }
    bytes.push(b'\n');
    if bytes.len() > limit {
        bytes.clear();
    }
    Ok(bytes)
}

pub(crate) fn jsonl_omission_record(
    index: usize,
    item: &BatchItemResult,
) -> std::io::Result<Vec<u8>> {
    let (url, kind) = match item {
        BatchItemResult::Success(s) => (&s.url, None),
        BatchItemResult::Failure(f) => (&f.url, Some(&f.kind)),
    };
    let mut omission = serde_json::json!({
        "index": index,
        "omitted": true,
        "ok": kind.is_none(),
        "truncated": true,
    });
    if let Some(kind) = kind {
        omission["kind"] = serde_json::json!(kind);
    }
    if url.len() <= 2048 {
        omission["url"] = serde_json::json!(url);
    }
    let mut bytes = serde_json::to_vec(&omission)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(crate) fn write_batch_jsonl(
    mut stdout: impl Write,
    item: &BatchItemResult,
) -> std::io::Result<()> {
    serde_json::to_writer(&mut stdout, item)?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

pub(crate) fn batch_jsonl_io_error(error: std::io::Error) -> Result<ExitCode, CliError> {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        Ok(ExitCode::SUCCESS)
    } else {
        Err(CliError::runtime("io_error", error))
    }
}

pub(crate) fn write_cli_output_file(
    path: &Path,
    bytes: &[u8],
    private_atomic: bool,
) -> Result<(), CliError> {
    if private_atomic {
        #[cfg(not(unix))]
        {
            let _ = (path, bytes);
            return Err(CliError::invalid_input(
                "private authenticated -o file writes are not yet supported on this platform",
            ));
        }
        #[cfg(unix)]
        pleb::context::write_private_file_atomic(path, bytes)
            .map_err(|e| CliError::runtime("io_error", e))
    } else {
        std::fs::write(path, bytes).map_err(|e| CliError::runtime("io_error", e))
    }
}

pub(crate) fn format_terminal_stdout(text: &str, is_tty: bool) -> Cow<'_, str> {
    if is_tty {
        pleb::extract::sanitize_terminal_text(text)
    } else {
        Cow::Borrowed(text)
    }
}

pub(crate) fn write_terminal_stdout(text: &str) {
    let rendered = format_terminal_stdout(text, std::io::stdout().is_terminal());
    print!("{rendered}");
}

pub(crate) fn println_terminal(text: &str) {
    let rendered = format_terminal_stdout(text, std::io::stdout().is_terminal());
    println!("{rendered}");
}

pub(crate) fn format_terminal_stderr_line(line: &str, is_tty: bool) -> Cow<'_, str> {
    if is_tty {
        pleb::extract::sanitize_terminal_line(line)
    } else {
        Cow::Borrowed(line)
    }
}

pub(crate) fn format_terminal_stderr_block(block: &str, is_tty: bool) -> Cow<'_, str> {
    if !is_tty {
        return Cow::Borrowed(block);
    }
    let mut out: Option<String> = None;
    let mut offset = 0;
    for segment in block.split('\n') {
        let cleaned = pleb::extract::sanitize_terminal_line(segment);
        match (&mut out, cleaned) {
            (Some(buf), cleaned) => {
                if offset > 0 {
                    buf.push('\n');
                }
                buf.push_str(&cleaned);
            }
            (None, Cow::Owned(cleaned)) => {
                let mut buf = String::with_capacity(block.len());
                buf.push_str(&block[..offset]);
                buf.push_str(&cleaned);
                out = Some(buf);
            }
            (None, Cow::Borrowed(_)) => {}
        }
        offset += segment.len() + 1;
    }
    match out {
        Some(buf) => Cow::Owned(buf),
        None => Cow::Borrowed(block),
    }
}

pub(crate) fn eprint_terminal_block(block: &str) {
    let rendered = format_terminal_stderr_block(block, std::io::stderr().is_terminal());
    eprint!("{rendered}");
}

pub(crate) fn eprintln_terminal_line(line: &str) {
    let rendered = format_terminal_stderr_line(line, std::io::stderr().is_terminal());
    eprintln!("{rendered}");
}

pub(crate) fn emit_cli_error(err: &CliError, json: bool) {
    if json {
        eprintln!("{}", cli_error_json(err));
    } else {
        eprintln_terminal_line(&plain_cli_error(err));
    }
}

pub(crate) fn cli_error_json(err: &CliError) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "error": err.message,
        "kind": err.kind,
        "exit_code": err.exit_code,
        "hint": err.hint.unwrap_or_else(|| fetch::recovery_hint(err.kind)),
    });
    if let Some(reason) = err.block_reason {
        payload["block_reason"] = serde_json::json!(reason);
    }
    payload
}

pub(crate) fn plain_cli_error(err: &CliError) -> String {
    let message = plain_error_message(&err.message, err.exit_code, err.block_reason);
    if err.kind == "invalid_citation"
        || (err.block_reason == Some(pleb::policy::BlockReason::LoginWall) && err.hint.is_some())
    {
        if let Some(hint) = err.hint {
            return format!("error: {message}; hint: {hint}");
        }
    }
    format!("error: {message}")
}

pub(crate) fn plain_error_message(
    message: &str,
    code: u8,
    reason: Option<pleb::policy::BlockReason>,
) -> String {
    match reason {
        Some(reason) if code == 2 => {
            format!("{message} [block_reason: {reason}; do not retry via pleb]")
        }
        _ => message.to_owned(),
    }
}

pub(crate) fn staged_asset_cue(res: &fetch::StagedAssetOutput, authenticated: bool) -> String {
    let staged = if authenticated {
        "1 file"
    } else {
        &res.staged_path
    };
    format!(
        "Status: {} | Bytes: {} | Staged: {staged}",
        res.status_code, res.byte_count
    )
}

pub(crate) fn feed_cue(
    bytes: usize,
    truncated: bool,
    max_entries: Option<usize>,
) -> Option<String> {
    if !truncated && bytes <= 12 * 1024 {
        return None;
    }
    Some(match max_entries {
        Some(limit) => format!("Feed: requested up to {limit} entries (--max-entries <N>)"),
        None => "Feed: pass --max-entries <N> to choose the entry count".into(),
    })
}

fn strip_scope_concealed(value: &mut String, scope: pleb::extract::ExtractionScope) {
    if scope != pleb::extract::ExtractionScope::Full {
        value.retain(|c| !pleb::extract::is_concealed_unicode(c));
    }
}

fn clean_manifest_line(value: &str, scope: pleb::extract::ExtractionScope) -> String {
    let mut out = pleb::extract::sanitize_terminal_line(value).into_owned();
    strip_scope_concealed(&mut out, scope);
    out
}

pub(crate) fn plain_manifest(
    title: &mut Option<String>,
    mime: Option<&str>,
    resources: &[pleb::extract::ResourceDescriptor],
    scope: pleb::extract::ExtractionScope,
    offset: usize,
    limit: Option<usize>,
) -> (String, bool, Option<usize>) {
    if let Some(title) = title {
        *title = clean_manifest_line(title, scope);
    }
    let raw_text = format!(
        "Title: {}\nContent-Type: {}\nResources: {}\n\n{}",
        title.as_deref().unwrap_or("(untitled)"),
        clean_manifest_line(mime.unwrap_or("unknown"), scope),
        resources.len(),
        pleb::extract::format_resource_manifest_markdown(resources)
    );
    let mut text = pleb::extract::sanitize_terminal_text(&raw_text).into_owned();
    text.retain(|c| c == '\n' || !c.is_control());
    strip_scope_concealed(&mut text, scope);
    let start = text.ceil_char_boundary(offset.min(text.len()));
    let end = text.floor_char_boundary(
        start
            .saturating_add(limit.unwrap_or(usize::MAX))
            .min(text.len()),
    );
    let truncated = end < text.len();
    (
        text[start..end].to_owned(),
        truncated,
        (truncated && end > start).then_some(end),
    )
}

pub(crate) fn markdown_source_cue(
    source: pleb::policy::SourceMode,
    strategy: &str,
) -> Option<String> {
    if source != pleb::policy::SourceMode::Auto {
        return None;
    }
    match strategy {
        "markdown_mirror" | "markdown_negotiated" => Some(format!(
            "Using {strategy}. Pass --source literal for live HTML and UI gates."
        )),
        "feed_rewrite" => {
            Some("Using feed_rewrite. Pass --source literal for live HTML.".to_string())
        }
        _ => None,
    }
}

pub(crate) fn find_result_cue(find: &pleb::extract::FindResult) -> String {
    if find.total_matches == 0 {
        if find.certified_absent {
            if find.checked_scope.is_empty() {
                "Find: 0 matches (certified absent across complete document)".to_string()
            } else {
                format!(
                    "Find: 0 matches (certified absent across complete {} document)",
                    find.checked_scope
                )
            }
        } else {
            "Find: 0 matches (incomplete document; absence not certified)".to_string()
        }
    } else {
        let noun = if find.total_matches == 1 {
            "match"
        } else {
            "matches"
        };
        match (find.expanded, find.complete) {
            (true, true) => format!("Find: {} {noun} (expanded)", find.total_matches),
            (false, true) => format!("Find: {} {noun}", find.total_matches),
            (true, false) => format!(
                "Find: {} {noun} (expanded; incomplete document)",
                find.total_matches
            ),
            (false, false) => format!("Find: {} {noun} (incomplete document)", find.total_matches),
        }
    }
}

pub(crate) fn fetch_stderr_cues(
    res: &fetch::FetchOutput,
    options: &FetchOptions,
    authenticated: bool,
    metadata_only: bool,
) -> Vec<String> {
    let mut cues = Vec::new();
    let surface = Surface::CliFetch;
    cues.extend(markdown_source_cue(options.source, &res.strategy));
    if let Some(ref find) = res.find_result {
        cues.push(find_result_cue(find));
    }
    if res.feed_ends.is_some() {
        cues.extend(feed_cue(
            res.content_bytes,
            res.truncated,
            options.extract.max_entries,
        ));
    }
    if !authenticated {
        if !metadata_only {
            cues.extend(res.title.as_ref().map(|title| format!("Title: {title}")));
        }
        cues.extend(pleb::extract::format_provenance_line(
            res.published_date.as_deref(),
            res.author.as_deref(),
        ));
        if !metadata_only {
            cues.extend(options.extract.sections_cue(
                res.pre_slice_sections.as_ref(),
                &res.content,
                surface,
            ));
        }
    }
    if options.resources == ResourcePolicy::None && options.stage_resources.is_empty() {
        cues.extend(fetch::format_resource_cue_with_details(
            &res.resources,
            surface,
            !authenticated,
        ));
    }
    if options.tools == ToolPolicy::None {
        cues.extend(pleb::extract::format_webmcp_cue_with_details(
            &res.tools,
            surface,
            !authenticated,
        ));
    }
    cues.extend(pleb::extract::format_ui_gates_cue_with_details(
        &res.ui_gates,
        InDomRescue::for_document(
            options.extract.format,
            options.extract.scope,
            !res.is_browser_rendered(),
        ),
        surface,
        !authenticated,
    ));
    cues.extend(fetch::format_staged_resources_line_with_details(
        &res.resources,
        !authenticated,
    ));
    cues
}

#[cfg(test)]
mod tests {
    use super::*;
    use pleb::policy::BlockReason;

    #[test]
    fn terminal_stdout_sanitizes_only_when_tty() {
        let payload = "ok\x1b[31mred\x1b[0m\x1b]52;c;cHdu\x07\u{009B}2J\roverwrite\nline2\x00\x7f";
        assert_eq!(format_terminal_stdout(payload, false), payload);
        assert_eq!(
            format_terminal_stdout(payload, true),
            "okred\noverwrite\nline2"
        );
        assert!(matches!(
            format_terminal_stdout("clean\nline2\tindented", true),
            Cow::Borrowed("clean\nline2\tindented")
        ));
    }

    #[test]
    fn terminal_stderr_line_and_block_sanitize_only_when_tty() {
        let line = "Title: safe\x1b[31mred\x1b[0m\x1b]0;spoof\x07\rFAKE\nStatus: 200\t\u{009B}1A";
        assert_eq!(format_terminal_stderr_line(line, false), line);
        assert_eq!(
            format_terminal_stderr_line(line, true),
            "Title: saferedFAKEStatus: 200"
        );

        let block = "Title: ok\x1b[31m!\x1b[0m\rspoof\nWarning: \x1b]52;c;abc\x07bad\tinfo\nStatus: 200\n\n";
        assert_eq!(format_terminal_stderr_block(block, false), block);
        assert_eq!(
            format_terminal_stderr_block(block, true),
            "Title: ok!spoof\nWarning: badinfo\nStatus: 200\n\n"
        );
        assert!(matches!(
            format_terminal_stderr_block("Status: 200\n\n", true),
            Cow::Borrowed("Status: 200\n\n")
        ));
        assert_eq!(
            format_terminal_stderr_block("\n\x1b[31mfirst\x1b[0m\nsecond\n", true),
            "\nfirst\nsecond\n"
        );
    }

    #[test]
    fn authenticated_login_wall_surfaces_session_expired_hint() {
        let login_err = || FetchError::Blocked {
            url: "https://app.example.com/dashboard".into(),
            status: 401,
            reason: BlockReason::LoginWall,
            detail: "authentication required".into(),
        };

        let unauth = CliError::from_fetch_with_auth(login_err(), false);
        assert_eq!(unauth.hint, None);
        assert_eq!(unauth.block_reason, Some(BlockReason::LoginWall));
        assert_eq!(
            cli_error_json(&unauth)["hint"],
            fetch::recovery_hint("blocked")
        );
        assert!(!plain_cli_error(&unauth).contains("hint:"));
        assert!(
            plain_cli_error(&unauth).contains("[block_reason: login_wall; do not retry via pleb]")
        );

        let auth = CliError::from_fetch_with_auth(login_err(), true);
        assert_eq!(auth.hint, Some(CliError::AUTH_LOGIN_WALL_HINT));
        assert_eq!(auth.block_reason, Some(BlockReason::LoginWall));
        assert_eq!(
            cli_error_json(&auth)["hint"],
            "Session cookies expired or rejected; refresh --storage-state or --cookie-header."
        );
        assert_eq!(cli_error_json(&auth)["block_reason"], "login_wall");
        let plain = plain_cli_error(&auth);
        assert!(plain.contains("[block_reason: login_wall; do not retry via pleb]"));
        assert!(plain.ends_with(
            "; hint: Session cookies expired or rejected; refresh --storage-state or --cookie-header."
        ));

        // Non-LoginWall authenticated blocks keep default recovery hint without session-expired text.
        let waf = CliError::from_fetch_with_auth(
            FetchError::Blocked {
                url: "https://app.example.com/dashboard".into(),
                status: 403,
                reason: BlockReason::EdgeWafBlock,
                detail: "waf blocked".into(),
            },
            true,
        );
        assert_eq!(waf.hint, None);
        assert_eq!(
            cli_error_json(&waf)["hint"],
            fetch::recovery_hint("blocked")
        );
        assert!(!plain_cli_error(&waf).contains("refresh --storage-state"));
    }

    #[test]
    fn find_result_cue_summarizes_absence_matches_and_sanitizes_on_tty() {
        use pleb::extract::FindResult;

        let absent_clean = FindResult {
            digest: Some("abc".into()),
            checked_scope: "clean".into(),
            complete: true,
            certified_absent: true,
            total_matches: 0,
            expanded: false,
            matches: Vec::new(),
        };
        assert_eq!(
            find_result_cue(&absent_clean),
            "Find: 0 matches (certified absent across complete clean document)"
        );

        let absent_incomplete = FindResult {
            digest: Some("abc".into()),
            checked_scope: "clean".into(),
            complete: false,
            certified_absent: false,
            total_matches: 0,
            expanded: false,
            matches: Vec::new(),
        };
        assert_eq!(
            find_result_cue(&absent_incomplete),
            "Find: 0 matches (incomplete document; absence not certified)"
        );

        let one_expanded = FindResult {
            digest: Some("abc".into()),
            checked_scope: "clean".into(),
            complete: true,
            certified_absent: false,
            total_matches: 1,
            expanded: true,
            matches: Vec::new(),
        };
        assert_eq!(find_result_cue(&one_expanded), "Find: 1 match (expanded)");

        let five_matches = FindResult {
            digest: Some("abc".into()),
            checked_scope: "clean".into(),
            complete: true,
            certified_absent: false,
            total_matches: 5,
            expanded: false,
            matches: Vec::new(),
        };
        assert_eq!(find_result_cue(&five_matches), "Find: 5 matches");

        let incomplete_match = FindResult {
            digest: Some("abc".into()),
            checked_scope: "clean".into(),
            complete: false,
            certified_absent: false,
            total_matches: 2,
            expanded: false,
            matches: Vec::new(),
        };
        assert_eq!(
            find_result_cue(&incomplete_match),
            "Find: 2 matches (incomplete document)"
        );

        let poisoned = FindResult {
            digest: None,
            checked_scope: "clean\x1b[31m\r\nspoof".into(),
            complete: true,
            certified_absent: true,
            total_matches: 0,
            expanded: false,
            matches: Vec::new(),
        };
        let poisoned_cue = find_result_cue(&poisoned);
        let tty_line = format_terminal_stderr_line(&poisoned_cue, true);
        assert_eq!(
            tty_line,
            "Find: 0 matches (certified absent across complete cleanspoof document)"
        );
    }
}
