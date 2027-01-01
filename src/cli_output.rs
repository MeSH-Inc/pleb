use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use pleb::arguments::{ArgumentError, Surface};
use pleb::auth;
use pleb::cli::{Cli, Command};
use pleb::context::{AuthenticatedContext, RuntimeConfig};
use pleb::daemon::DaemonStatusJson;
use pleb::extract::{ExtractOptions, ExtractionScope, InDomRescue, OutputFormat, SliceOrigin};
use pleb::fetch::{self, BatchItemResult, FetchError, FetchOptions};
use pleb::policy::ResourcePolicy;
use pleb::schema::{contract_catalog, SchemaOperation};
use pleb::search::SearchProviderStatus;
use pleb::surface::CliRuntimeErrorKind;
use pleb::transport::{cdp, cef};
use serde::Serialize;

use crate::skill_setup_command::SkillStatusEntry;
use crate::stdout_target::stdout_is_separate_pipe;

pub(crate) use pleb::context::write_private_file_atomic as write_file_atomic;

#[derive(Debug)]
pub(crate) struct CliError {
    pub(crate) message: String,
    pub(crate) kind: &'static str,
    pub(crate) hint: Option<&'static str>,
    pub(crate) block_reason: Option<pleb::policy::BlockReason>,
    pub(crate) saved_file: Option<Box<fetch::StagedArtifact>>,
    pub(crate) exit_code: u8,
    pub(crate) show_plain_hint: bool,
}

impl CliError {
    #[cfg(test)]
    pub(crate) const AUTH_LOGIN_WALL_HINT: &'static str = fetch::AUTH_LOGIN_WALL_HINT;

    pub(crate) fn with_exit(kind: &'static str, exit_code: u8, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind,
            hint: None,
            block_reason: None,
            saved_file: None,
            exit_code,
            show_plain_hint: false,
        }
    }

    pub(crate) fn invalid_input(message: impl Into<String>) -> Self {
        Self::with_exit("invalid_input", 6, message)
    }

    pub(crate) fn invalid_argument(error: ArgumentError, surface: Surface) -> Self {
        Self::invalid_input(error.render(surface))
    }

    pub(crate) fn from_fetch(err: FetchError) -> Self {
        Self::from_fetch_with_context(
            err,
            fetch::ErrorAdviceContext::CliFetch {
                authenticated: false,
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn from_fetch_with_auth(err: FetchError, authenticated: bool) -> Self {
        Self::from_fetch_with_context(err, fetch::ErrorAdviceContext::CliFetch { authenticated })
    }

    pub(crate) fn from_fetch_with_context(err: FetchError, ctx: fetch::ErrorAdviceContext) -> Self {
        let show_plain_hint = err.block_reason().is_some()
            || matches!(
                err,
                FetchError::HttpError {
                    status: 401 | 402,
                    ..
                } | FetchError::UnsupportedContentType { .. }
            )
            || matches!(
                &err,
                FetchError::Transport(inner)
                    if pleb::transport::transport_error_kind(inner)
                        == Some(pleb::transport::TransportErrorKind::ChallengeBlocked)
            );
        Self {
            hint: fetch::fetch_error_hint_for_context(&err, ctx),
            kind: err.kind(),
            block_reason: err.block_reason(),
            saved_file: err.saved_file().cloned().map(Box::new),
            exit_code: err.exit_code().clamp(1, 255) as u8,
            message: err.to_string(),
            show_plain_hint,
        }
    }

    pub(crate) fn runtime(kind: CliRuntimeErrorKind, err: impl std::fmt::Display) -> Self {
        Self::with_exit(kind.as_str(), 1, err.to_string())
    }

    pub(crate) fn with_hint(mut self, hint: Option<&'static str>) -> Self {
        self.hint = hint;
        self
    }

    pub(crate) fn response_too_large(message: impl Into<String>) -> Self {
        Self::with_exit("response_too_large", 8, message)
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
    pub(crate) fragment_matched: Option<&'a str>,
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub(crate) omitted_fields: &'a [String],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) focus_outcome: Option<pleb::extract::FocusOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) focus_section: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) find_result: Option<&'a pleb::extract::FindResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) structure: Option<&'a pleb::extract::structure_view::StructureView>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub(crate) resources: &'a [pleb::extract::ResourceDescriptor],
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub(crate) sections: &'a [pleb::extract::SectionMatch],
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
    pub(crate) build_id: &'static str,
    pub(crate) cronet_enabled: bool,
    pub(crate) cef_renderer: cef::RendererStatus,
    pub(crate) pdf_sandbox: pleb::extract::pdf::PdfContainmentReport,
    pub(crate) cdp_renderer: CdpStatusJson,
    pub(crate) daemon: DaemonStatusJson,
    pub(crate) state_dir: String,
    pub(crate) page_cache: pleb::policy::PageCacheStats,
    #[serde(
        default,
        skip_serializing_if = "pleb::policy::PageCacheStats::is_empty"
    )]
    pub(crate) docs_index_cache: pleb::policy::PageCacheStats,
    pub(crate) search_providers: BTreeMap<String, SearchProviderStatus>,
    pub(crate) search_onboarding: pleb::search::SearchOnboarding,
    pub(crate) agent_identity: auth::AgentIdentityStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) evidence_collections: Vec<pleb::evidence::ExposedEvidenceCollection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) skills: Vec<SkillStatusEntry>,
}

fn is_zero<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

#[derive(Serialize)]
pub(crate) struct SearchReadCliOutput {
    pub(crate) provider: &'static str,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) providers_used: Vec<&'static str>,
    pub(crate) items: Vec<BatchItemResult>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) timing_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) paced_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) collapsed_duplicates: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) site_dropped_results: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) omitted_results: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) fallback_from: Vec<pleb::search::FallbackEntry>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) cached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) estimated_credits: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) surcharge_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) site_source: Option<String>,
}

pub(crate) fn write_contract_catalog(
    mut writer: impl Write,
    operation: SchemaOperation,
) -> Result<(), CliError> {
    serde_json::to_writer_pretty(&mut writer, &contract_catalog(operation))
        .map_err(|err| CliError::runtime(CliRuntimeErrorKind::IoError, err))?;
    writer
        .write_all(b"\n")
        .and_then(|()| writer.flush())
        .map_err(|err| CliError::runtime(CliRuntimeErrorKind::IoError, err))
}

pub(crate) fn stdout_result(written: std::io::Result<()>) -> Result<(), CliError> {
    match written {
        Err(err) if err.kind() != std::io::ErrorKind::BrokenPipe => {
            Err(CliError::runtime(CliRuntimeErrorKind::IoError, err))
        }
        _ => Ok(()),
    }
}

pub(crate) fn print_json<T: Serialize>(value: &T) -> Result<(), CliError> {
    let encoded = serde_json::to_string(value)
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SerializationError, e))?;
    println!("{encoded}");
    Ok(())
}

pub(crate) fn emit_output<T: Serialize>(
    json: bool,
    quiet: bool,
    value: &T,
    text: impl FnOnce(&T),
) -> Result<ExitCode, CliError> {
    if json {
        print_json(value)?;
    } else if !quiet {
        text(value);
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn write_encoded_output(
    path: Option<&Path>,
    encoded: &str,
    private_atomic: bool,
) -> Result<(), CliError> {
    if let Some(path) = path {
        write_cli_output_file(path, format!("{encoded}\n").as_bytes(), private_atomic)
    } else {
        println!("{encoded}");
        Ok(())
    }
}

pub(crate) fn emit_plain_document(
    output: Option<&Path>,
    private_atomic: bool,
    cut: Option<String>,
    content: &str,
    stderr_lines: Option<Vec<String>>,
) -> Result<(), CliError> {
    if let Some(lines) = stderr_lines {
        let is_tty = std::io::stderr().is_terminal();
        let mut block = String::new();
        for line in lines {
            block.push_str(&format_terminal_stderr_line(&line, is_tty));
            block.push('\n');
        }
        block.push('\n');
        eprint!("{block}");
    }
    if let Some(path) = output {
        write_cli_output_file(path, content.as_bytes(), private_atomic)?;
    } else {
        if let Some(line) = cut {
            write_terminal_stdout(&line);
        }
        write_terminal_stdout(content);
    }
    Ok(())
}

pub(crate) fn format_coverage_caps(exact: bool, semantic: bool, unmetered: bool) -> Option<String> {
    let caps: Vec<&str> = [
        ("exact", exact),
        ("semantic", semantic),
        ("unmetered", unmetered),
    ]
    .into_iter()
    .filter_map(|(label, on)| on.then_some(label))
    .collect();
    (!caps.is_empty()).then(|| caps.join(" + "))
}

pub(crate) fn print_daemon_status(status: &DaemonStatusJson) {
    if status.running {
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
    let status_error = config
        .cdp_url
        .as_deref()
        .and_then(|raw| {
            cdp::validate_cdp_url(raw)
                .err()
                .map(|e| e.to_string())
                .or_else(|| {
                    config.proxy.is_active().then(|| {
                        "CDP renderer disabled while --proxy / PLEB_PROXY is active".into()
                    })
                })
        })
        .or_else(|| access.status_error.clone());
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
        return;
    }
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
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::IoError, e))?;
    Ok(buf)
}

pub(crate) const MAX_BATCH_STDIN_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn read_bounded_urls_stdin(
    max_bytes: usize,
    label: &str,
    max_urls: Option<usize>,
) -> Result<Vec<String>, CliError> {
    let mut raw = Vec::new();
    std::io::stdin()
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::IoError, e))?;
    if raw.len() > max_bytes {
        return Err(CliError::invalid_input(format!(
            "{label} exceeds {max_bytes} byte limit"
        )));
    }
    let text = String::from_utf8(raw)
        .map_err(|_| CliError::invalid_input(format!("{label} must be valid UTF-8")))?;
    let parsed = fetch::parse_batch_stdin(&text);
    if parsed.is_empty() {
        return Err(CliError::invalid_input("no URLs provided on stdin"));
    }
    if let Some(limit) = max_urls.filter(|&limit| parsed.len() > limit) {
        return Err(CliError::invalid_input(format!(
            "authenticated batch URL count ({}) exceeds limit of {limit}",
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
) -> Result<AuthenticatedContext, CliError> {
    use pleb::auth::storage_state::{now_unix_secs, CookieDomainPin, JarSource, PinnedCookieJar};

    let pin = CookieDomainPin::parse(cookie_domain)
        .map_err(|e| CliError::invalid_input(e.to_string()))?;
    let validated_origins = target_urls
        .iter()
        .map(|raw| {
            pin.validate_target_url_str(raw)
                .map_err(|e| CliError::invalid_input(e.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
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
    // Validate/create private --output-dir only after credential checks pass.
    if let Some(ref out_dir) = output_dir {
        pleb::context::ensure_private_dir(out_dir)
            .map_err(|e| CliError::invalid_input(format!("invalid --output-dir: {e}")))?;
    }
    Ok(AuthenticatedContext::new(config, jar, output_dir))
}

pub(crate) fn batch_jsonl_stdout() -> std::io::Result<impl Write> {
    use std::os::fd::AsFd;
    // Standard stdout silently discards EBADF.
    let descriptor = std::io::stdout().as_fd().try_clone_to_owned()?;
    Ok(std::io::BufWriter::new(std::fs::File::from(descriptor)))
}

pub(crate) const BATCH_BYTES: usize = 32 * 1024;

struct ByteCounter {
    bytes: usize,
    limit: Option<usize>,
}

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.bytes.saturating_add(buf.len());
        if self.limit.is_some_and(|limit| next >= limit) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "json exceeds budget",
            ));
        }
        self.bytes = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_len<T: Serialize + ?Sized>(value: &T) -> std::io::Result<usize> {
    let mut counter = ByteCounter {
        bytes: 0,
        limit: None,
    };
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.bytes)
}

fn json_len_below<T: Serialize + ?Sized>(
    value: &T,
    limit: usize,
) -> std::io::Result<Option<usize>> {
    let mut counter = ByteCounter {
        bytes: 0,
        limit: Some(limit),
    };
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => Ok(Some(counter.bytes)),
        Err(err) if err.is_io() && err.io_error_kind() == Some(std::io::ErrorKind::WriteZero) => {
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

fn decimal_digits(n: usize) -> usize {
    n.max(1).ilog10() as usize + 1
}

fn mutable_json_overhead(
    content: &str,
    sections: &[pleb::extract::SectionMatch],
    content_bytes: usize,
    truncated: bool,
    next_offset: Option<usize>,
    find_expanded: Option<bool>,
) -> std::io::Result<usize> {
    let sections_len = if sections.is_empty() {
        0
    } else {
        12 + json_len(sections)? // `,"sections":`
    };
    let next_offset_len = next_offset.map_or(0, |n| 15 + decimal_digits(n)); // `,"next_offset":`
    Ok(json_len(content)?
        + sections_len
        + decimal_digits(content_bytes)
        + usize::from(!truncated)
        + 4
        + next_offset_len
        + find_expanded.map_or(0, |e| if e { 4 } else { 5 }))
}

fn base_omission(index: usize, item: &BatchItemResult) -> (&str, Option<&str>, serde_json::Value) {
    let (url, kind) = match item {
        BatchItemResult::Success(s) => (s.url.as_str(), None),
        BatchItemResult::Failure(f) => (f.url.as_str(), Some(f.kind.as_str())),
    };
    let mut omission = serde_json::json!({ "index": index, "omitted": true });
    if let Some(kind) = kind {
        omission["kind"] = serde_json::json!(kind);
    }
    (url, kind, omission)
}

pub(crate) fn bounded_jsonl(
    index: usize,
    item: &BatchItemResult,
    limit: usize,
    markdown: bool,
) -> std::io::Result<Vec<u8>> {
    if let Some(len) = json_len_below(item, limit)? {
        let mut bytes = Vec::with_capacity(len + 1);
        serde_json::to_writer(&mut bytes, item)?;
        bytes.push(b'\n');
        return Ok(bytes);
    }

    let mut bytes = Vec::new();
    if let BatchItemResult::Success(original) = item {
        if let Some(orig_content) = original.content.as_deref().filter(|c| !c.is_empty()) {
            let orig_mutable = mutable_json_overhead(
                orig_content,
                &original.sections,
                original.content_bytes,
                original.truncated,
                original.next_offset,
                original.find_result.as_ref().map(|f| f.expanded),
            )?;
            let projected_find = original.find_result.as_ref().map(|_| false);
            let min_floor = 7 + usize::from(projected_find.is_some()) * 5;
            let max_full = limit.saturating_add(orig_mutable).saturating_sub(min_floor);
            if let Some(full_len) = json_len_below(item, max_full)? {
                let fixed_len = full_len - orig_mutable;
                let probe_len = |mid: usize| -> std::io::Result<usize> {
                    if let Some((content, sections, content_bytes, next_offset)) =
                        original.project_content_limit(mid, markdown)
                    {
                        Ok(fixed_len
                            + mutable_json_overhead(
                                &content,
                                &sections,
                                content_bytes,
                                true,
                                next_offset,
                                projected_find,
                            )?)
                    } else {
                        Ok(full_len)
                    }
                };
                let len0 = probe_len(0)?;
                if len0 < limit {
                    let (mut best_mid, mut best_len, mut low, mut hi) =
                        (0usize, len0, 1usize, orig_content.len());
                    while low < hi {
                        let mid = low + (hi - low) / 2;
                        let candidate_len = probe_len(mid)?;
                        if candidate_len < limit {
                            (best_mid, best_len, low) = (mid, candidate_len, mid + 1);
                        } else {
                            hi = mid;
                        }
                    }
                    let mut row = original.clone();
                    row.limit_content(best_mid, markdown);
                    bytes = Vec::with_capacity(best_len + 1);
                    serde_json::to_writer(&mut bytes, &row)?;
                    debug_assert_eq!(bytes.len(), best_len);
                }
            }
        }
    }
    if bytes.is_empty() || bytes.len() >= limit {
        let (url, kind, mut omission) = base_omission(index, item);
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
    let (url, kind, mut omission) = base_omission(index, item);
    omission["ok"] = serde_json::json!(kind.is_none());
    omission["truncated"] = serde_json::json!(true);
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
        Err(CliError::runtime(CliRuntimeErrorKind::IoError, error))
    }
}

pub(crate) fn write_cli_output_file(
    path: &Path,
    bytes: &[u8],
    private_atomic: bool,
) -> Result<(), CliError> {
    let res = if private_atomic {
        write_file_atomic(path, bytes)
    } else {
        std::fs::write(path, bytes)
    };
    res.map_err(|e| CliError::runtime(CliRuntimeErrorKind::IoError, e))
}

pub(crate) fn format_terminal_stdout(text: &str, is_tty: bool) -> Cow<'_, str> {
    if is_tty {
        pleb::extract::sanitize_terminal_text(text)
    } else {
        Cow::Borrowed(text)
    }
}

pub(crate) fn write_terminal_stdout(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let rendered = format_terminal_stdout(text, stdout.is_terminal());
    accept_closed_pipe(
        stdout
            .write_all(rendered.as_bytes())
            .and_then(|()| stdout.flush()),
    );
}

pub(crate) fn print_stdout(text: std::fmt::Arguments<'_>) {
    accept_closed_pipe(std::io::stdout().lock().write_fmt(text));
}

fn accept_closed_pipe(written: std::io::Result<()>) {
    if let Err(err) = written {
        assert!(
            err.kind() == std::io::ErrorKind::BrokenPipe,
            "failed printing to stdout: {err}"
        );
    }
}

pub(crate) fn pipes_page_text(cli: &Cli) -> bool {
    if cli.global.quiet || cli.global.json {
        return false;
    }
    let (format, output) = match &cli.command {
        Command::Fetch {
            command_line,
            arguments,
            ..
        } if !(command_line.jsonl || command_line.raw || command_line.stage) => {
            (arguments.document.format, &command_line.output)
        }
        Command::Extract {
            command_line,
            arguments,
        } => (arguments.document.format, &command_line.output),
        _ => return false,
    };
    format != OutputFormat::Html && output.is_none() && stdout_is_separate_pipe()
}

pub(crate) fn failure_line(row: &str, exit_code: u8, message: &str) -> String {
    format!(
        "[pleb: {row}failed with exit code {exit_code}: {}]\n",
        pleb::extract::sanitize_terminal_line(message)
    )
}

const CUT_LINE_BYTES: usize = 112;

pub(crate) fn reserve_cut_line(options: &mut ExtractOptions) {
    if options
        .max_bytes
        .is_some_and(|max| max >= 8 * CUT_LINE_BYTES)
    {
        options.cut_line_bytes = CUT_LINE_BYTES;
    }
}

pub(crate) fn cut_line(
    options: &ExtractOptions,
    content_bytes: usize,
    origin: SliceOrigin,
    next_offset: Option<usize>,
) -> Option<String> {
    let next = next_offset?;
    let (reason, resume) = if options.focus.is_some() {
        ("no --focus match", "continue without --focus at --offset")
    } else {
        ("truncated", "continue with --offset")
    };
    let shown = if origin.total_bytes > 0 {
        format!(
            ", showing bytes {}-{next} of {}",
            origin.start_offset, origin.total_bytes
        )
    } else {
        String::new()
    };
    let line = format!("[pleb: {reason}{shown}; {resume} {next}]\n\n");
    options
        .max_bytes
        .is_none_or(|max| max >= 8 * CUT_LINE_BYTES && content_bytes + line.len() <= max)
        .then_some(line)
}

pub(crate) fn println_terminal(text: &str) {
    println!(
        "{}",
        format_terminal_stdout(text, std::io::stdout().is_terminal())
    );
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
        match (&mut out, pleb::extract::sanitize_terminal_line(segment)) {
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
    out.map_or(Cow::Borrowed(block), Cow::Owned)
}

pub(crate) fn eprint_terminal_block(block: &str) {
    eprint!(
        "{}",
        format_terminal_stderr_block(block, std::io::stderr().is_terminal())
    );
}

pub(crate) fn eprintln_terminal_line(line: &str) {
    eprintln!(
        "{}",
        format_terminal_stderr_line(line, std::io::stderr().is_terminal())
    );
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
    if let Some(file) = &err.saved_file {
        payload["saved_file"] = serde_json::json!(file);
    }
    payload
}

pub(crate) fn plain_cli_error(err: &CliError) -> String {
    format!("error: {}", plain_cli_message(err))
}

pub(crate) fn plain_cli_message(err: &CliError) -> String {
    let message = plain_error_message(&err.message, err.exit_code, err.block_reason);
    match err.hint {
        Some(hint) if err.show_plain_hint || err.kind == "invalid_citation" => {
            format!("{message}; hint: {hint}")
        }
        _ => message,
    }
}

pub(crate) fn plain_error_message(
    message: &str,
    code: u8,
    reason: Option<pleb::policy::BlockReason>,
) -> String {
    match reason {
        Some(pleb::policy::BlockReason::RateLimited) if code == 2 => {
            format!("{message} [block_reason: rate_limited; wait before retrying]")
        }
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

fn clean_manifest_line(value: &str, scope: ExtractionScope) -> String {
    let mut out = pleb::extract::sanitize_terminal_line(value).into_owned();
    if scope != ExtractionScope::Full {
        out.retain(|c| !pleb::extract::is_concealed_unicode(c));
    }
    out
}

pub(crate) fn plain_manifest(
    title: &mut Option<String>,
    mime: Option<&str>,
    resources: &[pleb::extract::ResourceDescriptor],
    scope: ExtractionScope,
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
    text.retain(|c| {
        c == '\n'
            || (!c.is_control()
                && (scope == ExtractionScope::Full || !pleb::extract::is_concealed_unicode(c)))
    });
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
        "structured_api" => Some(
            "Using structured_api (escalated from JS shell). Pass --source literal for live HTML."
                .to_string(),
        ),
        _ => None,
    }
}

pub(crate) fn find_result_cue(find: &pleb::extract::FindResult) -> String {
    pleb::extract::format_find_cue(find)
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
    cues.extend(res.find_result.as_ref().map(find_result_cue));
    cues.extend(
        res.structure
            .as_ref()
            .map(|view| view.cue(Surface::CliFetch)),
    );
    if res.feed_ends.is_some() {
        cues.extend(feed_cue(
            res.content_bytes,
            res.truncated,
            options.extract.max_entries,
        ));
    }
    if !authenticated {
        if let Some(rep_line) = fetch::format_representation_line_for_strategy(
            &res.strategy,
            &res.final_url,
            res.representation_url.as_deref(),
        ) {
            cues.push(format!("URL: {}", res.final_url));
            cues.push(rep_line);
        }
        if !metadata_only {
            cues.extend(res.title.as_ref().map(|title| format!("Title: {title}")));
        }
        cues.extend(pleb::extract::format_provenance_line(
            res.published_date.as_deref(),
            res.author.as_deref(),
        ));
        if !metadata_only {
            if let Some(ref label) = res.fragment_matched {
                cues.push(format!(
                    "Fragment: {}",
                    pleb::extract::format_fragment_cue(label, res.slice_origin, surface)
                ));
            }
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
        use pleb::fetch::ErrorAdviceContext;

        let login_err = || FetchError::Blocked {
            url: "https://app.example.com/dashboard".into(),
            status: 401,
            reason: BlockReason::LoginWall,
            detail: "authentication required".into(),
        };

        let unauth = CliError::from_fetch_with_auth(login_err(), false);
        let expected_unauth = fetch::block_reason_hint(
            BlockReason::LoginWall,
            ErrorAdviceContext::CliFetch {
                authenticated: false,
            },
        );
        assert_eq!(unauth.hint, Some(expected_unauth));
        assert_eq!(unauth.block_reason, Some(BlockReason::LoginWall));
        assert_eq!(cli_error_json(&unauth)["hint"], expected_unauth);
        let unauth_plain = plain_cli_error(&unauth);
        assert!(unauth_plain.contains("[block_reason: login_wall; do not retry via pleb]"));
        assert!(unauth_plain.ends_with(&format!("; hint: {expected_unauth}")));
        assert!(!unauth_plain.contains(CliError::AUTH_LOGIN_WALL_HINT));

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

        // Non-LoginWall authenticated blocks never suggest external search or session-expired text.
        let waf = CliError::from_fetch_with_auth(
            FetchError::Blocked {
                url: "https://app.example.com/dashboard".into(),
                status: 403,
                reason: BlockReason::EdgeWafBlock,
                detail: "waf blocked".into(),
            },
            true,
        );
        let expected_waf = fetch::block_reason_hint(
            BlockReason::EdgeWafBlock,
            ErrorAdviceContext::CliFetch {
                authenticated: true,
            },
        );
        assert_eq!(waf.hint, Some(expected_waf));
        assert_eq!(cli_error_json(&waf)["hint"], expected_waf);
        let waf_plain = plain_cli_error(&waf);
        assert!(waf_plain.contains("[block_reason: edge_waf_block; do not retry via pleb]"));
        assert!(waf_plain.ends_with(&format!("; hint: {expected_waf}")));
        assert!(!waf_plain.contains("refresh --storage-state"));
        assert!(!waf_plain.contains("pleb search"));

        // RateLimited uses non-contradictory wait-before-retrying bracket wording.
        let rl = CliError::from_fetch(FetchError::Blocked {
            url: "https://api.example.com/v1".into(),
            status: 429,
            reason: BlockReason::RateLimited,
            detail: "rate limited".into(),
        });
        let rl_plain = plain_cli_error(&rl);
        assert!(rl_plain.contains("[block_reason: rate_limited; wait before retrying]"));
        assert!(!rl_plain.contains("do not retry via pleb"));
        assert!(rl_plain.contains("; hint: Rate limited by origin;"));

        // HTTP 401/402 and TransportErrorKind::ChallengeBlocked surface plain hints while keeping exit codes frozen.
        let pay = CliError::from_fetch(FetchError::HttpError {
            url: "https://pay.example.com/article".into(),
            status: 402,
        });
        assert_eq!(pay.exit_code, 3);
        assert_eq!(pay.kind, "http_error");
        assert!(plain_cli_error(&pay).contains("; hint: Origin requires payment (HTTP 402)."));

        let unauth_401 = CliError::from_fetch_with_auth(
            FetchError::HttpError {
                url: "https://app.example.com/api".into(),
                status: 401,
            },
            true,
        );
        assert_eq!(unauth_401.exit_code, 3);
        assert_eq!(unauth_401.kind, "http_error");
        assert!(plain_cli_error(&unauth_401)
            .ends_with(&format!("; hint: {}", CliError::AUTH_LOGIN_WALL_HINT)));

        let ch_tr = CliError::from_fetch(FetchError::Transport(anyhow::Error::new(
            pleb::transport::TransportError::new(
                pleb::transport::TransportErrorKind::ChallengeBlocked,
                "interstitial",
            ),
        )));
        assert_eq!(ch_tr.exit_code, 1);
        assert!(plain_cli_error(&ch_tr).contains("; hint: Pivot to another source"));
    }

    #[test]
    fn cli_error_json_surfaces_typed_transport_hints_and_keeps_exits_frozen() {
        use pleb::transport::{TransportError, TransportErrorKind};

        for (kind, expected_exit, expected_hint) in [
            (
                TransportErrorKind::InvalidSelector,
                1u8,
                fetch::CLI_INVALID_SELECTOR_HINT,
            ),
            (
                TransportErrorKind::RedirectBlocked,
                1u8,
                fetch::REDIRECT_BLOCKED_HINT,
            ),
            (TransportErrorKind::Canceled, 1u8, fetch::CANCELED_HINT),
            (
                TransportErrorKind::Network,
                7u8,
                fetch::recovery_hint("transport"),
            ),
        ] {
            let err = CliError::from_fetch(FetchError::Transport(anyhow::Error::new(
                TransportError::new(kind, "synthetic"),
            )));
            assert_eq!(err.exit_code, expected_exit);
            let json = cli_error_json(&err);
            assert_eq!(json["kind"], "transport");
            assert_eq!(json["exit_code"], expected_exit);
            assert_eq!(json["hint"], expected_hint);
            assert!(!plain_cli_error(&err).contains("hint:"));
        }

        let mismatch = CliError::from_fetch(FetchError::DigestMismatch {
            expected: "aaa".into(),
            actual: "bbb".into(),
        });
        assert_eq!(mismatch.exit_code, 8);
        assert_eq!(
            cli_error_json(&mismatch)["hint"],
            fetch::recovery_hint("digest_mismatch")
        );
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
            terms: Vec::new(),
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
            terms: Vec::new(),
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
            terms: Vec::new(),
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
            terms: Vec::new(),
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
            terms: Vec::new(),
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
            terms: Vec::new(),
        };
        let poisoned_cue = find_result_cue(&poisoned);
        let tty_line = format_terminal_stderr_line(&poisoned_cue, true);
        assert_eq!(
            tty_line,
            "Find: 0 matches (certified absent across complete cleanspoof document)"
        );
    }

    #[test]
    fn clipped_search_read_shows_pinned_section_or_safe_offset_without_inventing_a_match() {
        use pleb::extract::FocusOutcome;
        use pleb::policy::SourceMode;
        use pleb::search::read::format_read_cues;
        let mut row = sample_batch_success("A short excerpt".into());
        row.truncated = true;
        row.next_offset = Some(121);
        row.warning = Some("entry count limit".into());
        let cues =
            |r: &fetch::BatchItemSuccess| format_read_cues(r, SourceMode::Literal, true).join("\n");
        let prefix = cues(&row);
        assert!(prefix.contains("Outcome: complete | Truncated: true"));
        assert!(prefix.contains("Warning: entry count limit"));
        assert!(prefix.contains("--offset 121 --source literal --no-links"));
        row.focus_outcome = Some(FocusOutcome::Ranked);
        row.focus_section = Some("What's new".into());
        let ranked = cues(&row);
        assert!(ranked.contains("Focus: ranked"));
        assert!(ranked.contains("Section: What's new"));
        assert!(ranked.contains(r"--section 'What'\''s new'"));
        assert!(ranked.contains(&format!("--expect-sha256 {}", row.acquired_sha256)));
        row.focus_outcome = Some(FocusOutcome::NoMatch);
        row.focus_section = None;
        let miss = cues(&row);
        assert!(miss.contains("Focus: no_match") && miss.contains("--outline"));
        assert!(!miss.contains("--offset"));
    }

    fn sample_batch_success(content: String) -> fetch::BatchItemSuccess {
        fetch::BatchItemSuccess {
            url: "https://example.org/docs/page".into(),
            ok: true,
            final_url: "https://example.org/docs/page".into(),
            representation_url: None,
            status_code: 200,
            content_type: Some("text/html".into()),
            title: Some("Sample Page".into()),
            author: None,
            published_date: None,
            strategy: "cronet".into(),
            content_outcome: fetch::ContentOutcome::Complete,
            acquired_sha256: "a".repeat(64),
            escalated: false,
            cached: false,
            truncated: false,
            next_offset: None,
            feed_ends: None,
            slice_origin: pleb::extract::SliceOrigin {
                start_offset: 120,
                source_bytes: content.len(),
                ..Default::default()
            },
            timing_ms: 42,
            content_bytes: content.len(),
            warning: None,
            fragment_matched: None,
            omitted_fields: Vec::new(),
            focus_outcome: None,
            focus_section: None,
            find_result: None,
            content: Some(content),
            resources: Vec::new(),
            sections: Vec::new(),
            ui_gates: Vec::new(),
        }
    }

    #[test]
    fn bounded_jsonl_short_circuits_oversized_resources_into_omission_stub() {
        use pleb::extract::{ResourceDescriptor, ResourceKind, ResourceSalience};

        let mut row = sample_batch_success("Hello world ".repeat(200));
        row.resources = (0..2400)
            .map(|i| ResourceDescriptor {
                identifier: format!("r{i}"),
                kind: ResourceKind::Image,
                url: format!("https://cdn.example.org/assets/image-{i:04}.png"),
                salience: ResourceSalience::High,
                mime_hint: Some("image/png".into()),
                section_heading: Some("Gallery".into()),
                label: Some(format!("Photo {i}")),
                dimensions: Some((1280, 720)),
                staged_path: None,
                byte_count: None,
                content_type: None,
                acquired_sha256: None,
            })
            .collect();
        let limit = 16 * 1024;
        let record = bounded_jsonl(7, &BatchItemResult::Success(Box::new(row)), limit, true)
            .expect("oversized resources must emit omission stub cleanly");
        assert!(record.len() <= limit);
        assert!(record.ends_with(b"\n"));
        let val: serde_json::Value = serde_json::from_slice(&record).unwrap();
        assert_eq!(val["index"], 7);
        assert_eq!(val["omitted"], true);
        assert_eq!(val["ok"], true);
        assert_eq!(val["truncated"], true);
        assert_eq!(val["url"], "https://example.org/docs/page");
    }

    #[test]
    fn bounded_jsonl_byte_exact_fit_with_sections_next_offset_find_result_and_feed_ends() {
        use pleb::extract::{FeedBoundary, FindResult, SectionMatch};

        // 1. Sections + next_offset mutation (truncated false -> true, next_offset None -> Some).
        let sec_body = format!(
            "## Alpha\n\n{}\n\n## Beta\n\n{}",
            "alpha line \"quoted\" ".repeat(80),
            "beta line ".repeat(80)
        );
        let split = sec_body.find("## Beta").unwrap();
        let mut with_sections = sample_batch_success(sec_body.clone());
        with_sections.sections = vec![
            SectionMatch {
                selector: "Alpha".into(),
                matched: true,
                content_bytes: split,
                truncated: false,
                warning: None,
                delivered_ranges: std::iter::once(0..split).collect(),
            },
            SectionMatch {
                selector: "Beta".into(),
                matched: true,
                content_bytes: sec_body.len() - split,
                truncated: false,
                warning: None,
                delivered_ranges: std::iter::once(split..sec_body.len()).collect(),
            },
        ];
        let limit = 1200;
        let rec = bounded_jsonl(
            0,
            &BatchItemResult::Success(Box::new(with_sections)),
            limit,
            true,
        )
        .unwrap();
        assert!(rec.len() <= limit);
        let val: serde_json::Value = serde_json::from_slice(&rec).unwrap();
        assert_eq!(val["truncated"], true);
        assert!(val["next_offset"].as_u64().unwrap() > 120);
        assert_eq!(val["sections"].as_array().unwrap().len(), 2);
        assert_eq!(val["sections"][1]["truncated"], true);

        // 2. FindResult expanded true -> false and next_offset cleared even when initially Some.
        let mut with_find = sample_batch_success("match context line\n".repeat(120));
        with_find.next_offset = Some(999);
        with_find.find_result = Some(FindResult {
            digest: Some("b".repeat(64)),
            checked_scope: "clean".into(),
            complete: true,
            certified_absent: false,
            total_matches: 1,
            expanded: true,
            matches: Vec::new(),
            terms: Vec::new(),
        });
        let find_rec = bounded_jsonl(
            1,
            &BatchItemResult::Success(Box::new(with_find)),
            1024,
            true,
        )
        .unwrap();
        assert!(find_rec.len() <= 1024);
        let find_val: serde_json::Value = serde_json::from_slice(&find_rec).unwrap();
        assert_eq!(find_val["truncated"], true);
        assert_eq!(find_val["find_result"]["expanded"], false);
        assert!(find_val.get("next_offset").is_none());

        // 3. Feed boundaries snap cleanly with byte-exact prediction.
        let first = "## Entry 1\n\nSummary body";
        let second = format!("{first}\n\n## Entry 2\n\n{}", "quoted \"item\" ".repeat(80));
        let mut with_feed = sample_batch_success(second.clone());
        with_feed.feed_ends = Some(vec![
            FeedBoundary {
                end: first.len(),
                next_offset: Some(first.len()),
            },
            FeedBoundary {
                end: second.len(),
                next_offset: None,
            },
        ]);
        let feed_rec =
            bounded_jsonl(2, &BatchItemResult::Success(Box::new(with_feed)), 900, true).unwrap();
        assert!(feed_rec.len() <= 900);
        let feed_val: serde_json::Value = serde_json::from_slice(&feed_rec).unwrap();
        assert_eq!(feed_val["content"], first);
        assert_eq!(feed_val["content_bytes"], first.len());
        assert_eq!(feed_val["next_offset"], first.len());
        assert_eq!(feed_val["truncated"], true);
    }
}
