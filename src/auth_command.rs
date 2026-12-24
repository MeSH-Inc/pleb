use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::process::ExitCode;
#[cfg(unix)]
use std::sync::atomic::Ordering;

use pleb::auth::{self, CredentialProvider, CredentialSource, SecretString};
use pleb::cli::AuthAction;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::search::{self, SearchProviderStatus};
use pleb::surface::CliRuntimeErrorKind;
use serde::Serialize;

use crate::cli_output::{print_json, CliError};

#[derive(Serialize)]
pub(crate) struct AuthStatusJson {
    #[serde(flatten)]
    search_providers: BTreeMap<String, SearchProviderStatus>,
    agent_identity: auth::AgentIdentityStatus,
    cdp_access: auth::CdpAccessStatus,
}

pub(crate) fn run_sync_auth(
    action: AuthAction,
    config: &RuntimeConfig,
    quiet: bool,
    json: bool,
) -> Result<ExitCode, CliError> {
    match action {
        AuthAction::Set {
            provider,
            stdin,
            dialog,
            storage,
        } => {
            let secret = if stdin {
                read_secret_from_stdin(provider)?
            } else if dialog && !std::io::stdin().is_terminal() {
                read_secret_from_dialog(provider)?
            } else {
                read_secret_from_tty(provider)?
            };
            let source =
                auth::set_credential(&config.state_dir, provider, secret.as_str(), storage)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
            drop(secret);
            if provider.is_search_provider() {
                search::clear_provider_cooldown(&config.state_dir, provider)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
            }
            if json {
                print_json(&serde_json::json!({
                    "provider": provider.as_str(),
                    "stored": true,
                    "source": source,
                }))?;
            } else if !quiet {
                println!(
                    "Stored {} credential ({})",
                    provider.as_str(),
                    credential_source_label(source)
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::Remove { provider, storage } => {
            let removed = auth::remove_credential(&config.state_dir, provider, storage)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
            if provider.is_search_provider() {
                search::clear_provider_cooldown(&config.state_dir, provider)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
            }
            let environment_override = auth::environment_override(provider)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
            let env_var_still_set = environment_override.is_some();
            if let Some(variable) = environment_override {
                eprintln!(
                    "warning: {variable} still supplies {} and will continue to take precedence",
                    provider.as_str()
                );
            }
            if json {
                print_json(&serde_json::json!({
                    "provider": provider.as_str(),
                    "removed": !removed.is_empty(),
                    "removed_from": removed,
                    "env_var_still_set": env_var_still_set,
                }))?;
            } else if !quiet {
                if removed.is_empty() {
                    println!("No stored {} credential found", provider.as_str());
                } else {
                    let stores: Vec<&'static str> = removed
                        .iter()
                        .copied()
                        .map(credential_source_label)
                        .collect();
                    println!(
                        "Removed {} credential ({})",
                        provider.as_str(),
                        stores.join(", ")
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::Export { include } => {
            #[derive(serde::Serialize)]
            struct ExportBundleJson<'a> {
                env_var: &'static str,
                providers: &'a [&'static str],
                value: &'a str,
            }
            let exported = auth::export_credential_bundle(&config.state_dir, &include)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
            let providers: Vec<&str> = exported.providers.iter().map(|p| p.as_str()).collect();
            if json {
                print_json(&ExportBundleJson {
                    env_var: auth::bundle::BUNDLE_ENV,
                    providers: &providers,
                    value: exported.value.as_str(),
                })?;
            } else {
                println!("{}", exported.value.as_str());
                if !quiet {
                    eprintln!(
                        "Exported {} as one {} value. Store it as a secret in the sandbox or cloud environment, not in a repository or shell profile.",
                        providers.join(", "),
                        auth::bundle::BUNDLE_ENV
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::ImportEnv {
            storage,
            force,
            dry_run,
        } => {
            let report =
                auth::import_search_env_credentials(&config.state_dir, storage, force, dry_run)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
            if !dry_run {
                for entry in &report.imported {
                    if let Some(provider) = CredentialProvider::from_name(entry.provider) {
                        let _ = search::clear_provider_cooldown(&config.state_dir, provider);
                    }
                }
            }
            if json {
                print_json(&report)?;
            } else if !quiet {
                if report.imported.is_empty() && report.skipped.is_empty() {
                    println!("No search provider environment variables are set to import.");
                } else {
                    for entry in &report.imported {
                        let suffix = report
                            .source
                            .map(|s| format!(" ({})", credential_source_label(s)))
                            .unwrap_or_default();
                        println!(
                            "{}: {} from {}{}",
                            entry.provider, entry.status, entry.env_var, suffix
                        );
                    }
                    for entry in &report.skipped {
                        println!(
                            "{}: {} (pass --force to overwrite from {})",
                            entry.provider, entry.status, entry.env_var
                        );
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::Status { signing } => {
            let all_creds = auth::resolve_all_provider_results(&config.state_dir)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
            let search_providers =
                search::search_provider_statuses_from_results(&config.state_dir, &all_creds)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
            let agent_identity =
                auth::agent_identity_status_from_results(&all_creds, signing.no_web_bot_auth);
            let cdp_access = auth::cdp_access_status_from_results(&all_creds);
            let payload = AuthStatusJson {
                search_providers,
                agent_identity,
                cdp_access,
            };
            if json {
                print_json(&payload)?;
            } else {
                print_auth_statuses(&payload);
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::InitWebBotAuth {
            agent,
            storage,
            force,
        } => {
            let res = auth::init_web_bot_auth(&config.state_dir, &agent, storage, force)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
            for provider in [
                CredentialProvider::WebBotAuthJwk,
                CredentialProvider::WebBotAuthAgent,
            ] {
                if let Some(variable) = auth::environment_override(provider)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?
                {
                    eprintln!(
                        "warning: {variable} supplies {} and will take precedence over the stored credential",
                        provider.as_str()
                    );
                }
            }
            if json {
                print_json(&res)?;
            } else if !quiet {
                println!("Initialized Web Bot Auth identity (keyid: {})", res.keyid);
                println!(
                    "  Agent URL: {} ({})",
                    res.agent_url,
                    credential_source_label(res.agent_source)
                );
                println!(
                    "  Private JWK: stored ({})",
                    credential_source_label(res.jwk_source)
                );
                println!("  Publish this JSON at {}:", res.directory_url);
                let pretty = serde_json::to_string_pretty(&res.directory_json)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SerializationError, e))?;
                println!("{pretty}");
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::Setup { .. } | AuthAction::Budget { .. } => {
            unreachable!("auth setup and budget are async")
        }
    }
}

const MAX_SECRET_INPUT_BYTES: usize = 4096;

pub(crate) fn validate_secret_input(
    provider: CredentialProvider,
    raw: &mut [u8],
) -> Result<SecretString, CliError> {
    if raw.len() > MAX_SECRET_INPUT_BYTES {
        auth::zeroize_bytes(raw);
        return Err(CliError::invalid_input(
            "credential input exceeds 4096-byte limit",
        ));
    }
    let result = match std::str::from_utf8(raw) {
        Ok(text) => {
            let trimmed = text.trim();
            let allow_json_ws = provider == CredentialProvider::WebBotAuthJwk;
            let has_disallowed_byte = trimmed.bytes().any(|b| {
                !b.is_ascii()
                    || (b.is_ascii_control()
                        && !(allow_json_ws && matches!(b, b'\n' | b'\r' | b'\t')))
            });
            if trimmed.is_empty() {
                Err(CliError::invalid_input("credential cannot be empty"))
            } else if has_disallowed_byte {
                Err(CliError::invalid_input(if allow_json_ws {
                    "credential must contain printable ASCII or JSON whitespace only"
                } else {
                    "credential must be a single line of printable ASCII characters"
                }))
            } else {
                Ok(SecretString::new(trimmed.to_string()))
            }
        }
        Err(_) => Err(CliError::invalid_input(
            "credential must be printable ASCII",
        )),
    };
    auth::zeroize_bytes(raw);
    result
}

fn read_secret_from_stdin(provider: CredentialProvider) -> Result<SecretString, CliError> {
    let mut buf = Vec::new();
    let mut limited = std::io::stdin().take((MAX_SECRET_INPUT_BYTES + 1) as u64);
    if let Err(err) = limited.read_to_end(&mut buf) {
        auth::zeroize_bytes(&mut buf);
        return Err(CliError::runtime(CliRuntimeErrorKind::IoError, err));
    }
    validate_secret_input(provider, &mut buf)
}

fn read_secret_from_tty(provider: CredentialProvider) -> Result<SecretString, CliError> {
    let mut buf = read_hidden_tty_line(&format!(
        "Enter {} ({}): ",
        provider.as_str(),
        provider.env_var()
    ))?;
    validate_secret_input(provider, &mut buf)
}

/// Reads one line from the controlling terminal with echo disabled. The caller owns zeroizing
/// the returned bytes.
fn read_hidden_tty_line(prompt: &str) -> Result<Vec<u8>, CliError> {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::AtomicBool;

    static TTY_INTERRUPTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn handle_tty_interrupt(_sig: libc::c_int) {
        TTY_INTERRUPTED.store(true, Ordering::SeqCst);
    }

    struct EchoGuard {
        fd: libc::c_int,
        orig_termios: libc::termios,
        prev_sigint: libc::sigaction,
        prev_sigterm: libc::sigaction,
    }

    impl Drop for EchoGuard {
        fn drop(&mut self) {
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.orig_termios);
                libc::sigaction(libc::SIGINT, &self.prev_sigint, std::ptr::null_mut());
                libc::sigaction(libc::SIGTERM, &self.prev_sigterm, std::ptr::null_mut());
            }
            let _ = writeln!(std::io::stderr());
        }
    }

    if !std::io::stdin().is_terminal() {
        return Err(CliError::invalid_input(
            "stdin is not a terminal; pass --stdin to read a credential from a pipe",
        ));
    }

    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/tty")
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::IoError, e))?;
    let fd = tty.as_raw_fd();

    let mut orig_termios: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut orig_termios) } != 0 {
        return Err(CliError::runtime(
            CliRuntimeErrorKind::IoError,
            std::io::Error::last_os_error(),
        ));
    }

    TTY_INTERRUPTED.store(false, Ordering::SeqCst);

    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = handle_tty_interrupt as *const () as libc::sighandler_t;
    sa.sa_flags = 0; // Explicitly omit SA_RESTART so Ctrl-C interrupts read() with EINTR.
    unsafe {
        libc::sigemptyset(&mut sa.sa_mask);
    }

    let mut prev_sigint: libc::sigaction = unsafe { std::mem::zeroed() };
    if unsafe { libc::sigaction(libc::SIGINT, &sa, &mut prev_sigint) } != 0 {
        return Err(CliError::runtime(
            CliRuntimeErrorKind::IoError,
            std::io::Error::last_os_error(),
        ));
    }

    let mut prev_sigterm: libc::sigaction = unsafe { std::mem::zeroed() };
    if unsafe { libc::sigaction(libc::SIGTERM, &sa, &mut prev_sigterm) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::sigaction(libc::SIGINT, &prev_sigint, std::ptr::null_mut());
        }
        return Err(CliError::runtime(CliRuntimeErrorKind::IoError, err));
    }

    let mut noecho = orig_termios;
    noecho.c_lflag &= !(libc::ECHO | libc::ECHONL);
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &noecho) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::sigaction(libc::SIGINT, &prev_sigint, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &prev_sigterm, std::ptr::null_mut());
        }
        return Err(CliError::runtime(CliRuntimeErrorKind::IoError, err));
    }

    let guard = EchoGuard {
        fd,
        orig_termios,
        prev_sigint,
        prev_sigterm,
    };

    eprint!("{prompt}");
    let _ = std::io::stderr().flush();

    let mut buf = Vec::new();
    let mut byte = 0u8;
    loop {
        let n = unsafe { libc::read(fd, (&mut byte as *mut u8).cast::<libc::c_void>(), 1) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) || TTY_INTERRUPTED.load(Ordering::SeqCst) {
                auth::zeroize_bytes(&mut buf);
                drop(guard);
                return Err(CliError {
                    message: "interrupted".to_string(),
                    kind: CliRuntimeErrorKind::Interrupted.as_str(),
                    hint: None,
                    block_reason: None,
                    exit_code: 130,
                });
            }
            auth::zeroize_bytes(&mut buf);
            drop(guard);
            return Err(CliError::runtime(CliRuntimeErrorKind::IoError, err));
        }
        if n == 0 || byte == b'\n' {
            break;
        }
        buf.push(byte);
        if buf.len() > MAX_SECRET_INPUT_BYTES {
            break;
        }
    }

    drop(guard);
    if TTY_INTERRUPTED.load(Ordering::SeqCst) {
        auth::zeroize_bytes(&mut buf);
        return Err(CliError {
            message: "interrupted".to_string(),
            kind: CliRuntimeErrorKind::Interrupted.as_str(),
            hint: None,
            block_reason: None,
            exit_code: 130,
        });
    }

    Ok(buf)
}

const ASKPASS_ENV: &str = "PLEB_ASKPASS";
/// Long enough to sign up and copy a key, short enough that an agent's command timeout and
/// a forgotten dialog behind other windows do not leave the run hanging.
const DIALOG_TIMEOUT_SECS: u32 = 180;

/// AppleScript run handler: `argv` is the prompt, then the window title. It prints the hidden
/// answer, or nothing when the user chooses Skip or the dialog times out.
const MACOS_DIALOG_SCRIPT: [&str; 6] = [
    "on run argv",
    "activate",
    "set reply to display dialog (item 1 of argv) with title (item 2 of argv) default answer \"\" buttons {\"Skip\", \"Save\"} default button \"Save\" with hidden answer giving up after ((item 3 of argv) as integer)",
    "if button returned of reply is \"Save\" then return text returned of reply",
    "return \"\"",
    "end run",
];

/// A program that shows a prompt, reads one secret without echo and prints it on stdout.
struct SecretDialog {
    command: std::process::Command,
    /// Exit code the program uses when the user cancels, which reads as a skip.
    cancel_code: Option<i32>,
}

fn dialog_unavailable(reason: impl std::fmt::Display) -> CliError {
    CliError {
        message: format!(
            "no secure dialog is available ({reason}); the user must run the same command without --dialog in their own terminal, or set {ASKPASS_ENV} to a program that prompts for the key"
        ),
        kind: CliRuntimeErrorKind::DialogUnavailable.as_str(),
        hint: Some(
            "Ask the user to run `pleb auth setup --providers <names>` in their own terminal. Never ask for the key in chat or build a command containing it. In containers and cloud sandboxes, set PLEB_CREDENTIALS from `pleb auth export` on a machine that has the keys.",
        ),
        block_reason: None,
        exit_code: 6,
    }
}

/// Picks the dialog program: `PLEB_ASKPASS` when set, else `osascript` on macOS, else `zenity`
/// or `kdialog` under a graphical Linux session. System programs are run from fixed paths.
fn secret_dialog(prompt: &str) -> Result<SecretDialog, CliError> {
    use std::process::Command;

    if let Some(program) = std::env::var_os(ASKPASS_ENV).filter(|value| !value.is_empty()) {
        let mut command = Command::new(program);
        command.arg(prompt);
        return Ok(SecretDialog {
            command,
            cancel_code: None,
        });
    }
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return Err(dialog_unavailable("this is an SSH session"));
    }
    if cfg!(target_os = "macos") {
        let mut command = Command::new("/usr/bin/osascript");
        for line in MACOS_DIALOG_SCRIPT {
            command.args(["-e", line]);
        }
        command.args([prompt, "pleb", &DIALOG_TIMEOUT_SECS.to_string()]);
        return Ok(SecretDialog {
            command,
            cancel_code: None,
        });
    }
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Err(dialog_unavailable("no graphical session"));
    }
    let zenity = std::path::Path::new("/usr/bin/zenity");
    if zenity.is_file() {
        let mut command = Command::new(zenity);
        command.args(["--entry", "--hide-text", "--title=pleb"]);
        command.arg(format!("--text={prompt}"));
        command.arg(format!("--timeout={DIALOG_TIMEOUT_SECS}"));
        return Ok(SecretDialog {
            command,
            cancel_code: Some(1),
        });
    }
    let kdialog = std::path::Path::new("/usr/bin/kdialog");
    if kdialog.is_file() {
        let mut command = Command::new(kdialog);
        command.args(["--title", "pleb", "--password", prompt]);
        return Ok(SecretDialog {
            command,
            cancel_code: Some(1),
        });
    }
    Err(dialog_unavailable(
        "neither zenity nor kdialog is installed",
    ))
}

/// Asks for one secret through the dialog program. An empty result means the user skipped.
/// The caller owns zeroizing the returned bytes.
fn read_hidden_dialog_line(prompt: &str) -> Result<Vec<u8>, CliError> {
    let SecretDialog {
        mut command,
        cancel_code,
    } = secret_dialog(prompt)?;
    eprintln!(
        "  Waiting for the pleb key dialog (closes after {} minutes).",
        DIALOG_TIMEOUT_SECS / 60
    );
    auth::scrub_sensitive_env(&mut command);
    let output = command
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|e| dialog_unavailable(format!("cannot start the dialog program: {e}")))?;
    let mut answer = output.stdout;
    if !output.status.success() {
        auth::zeroize_bytes(&mut answer);
        let code = output.status.code();
        if code.is_some() && code == cancel_code {
            return Ok(Vec::new());
        }
        return Err(dialog_unavailable("the dialog program failed"));
    }
    while matches!(answer.last(), Some(b'\n' | b'\r')) {
        answer.pop();
    }
    Ok(answer)
}

fn read_secret_from_dialog(provider: CredentialProvider) -> Result<SecretString, CliError> {
    let mut buf = read_hidden_dialog_line(&format!(
        "Enter the {} credential for pleb ({}).\n\npleb stores it locally and never prints it.",
        provider.as_str(),
        provider.env_var()
    ))?;
    if buf.trim_ascii().is_empty() {
        auth::zeroize_bytes(&mut buf);
        return Err(CliError::invalid_input(format!(
            "no {} credential was entered",
            provider.as_str()
        )));
    }
    validate_secret_input(provider, &mut buf)
}

pub(crate) fn credential_source_label(source: CredentialSource) -> &'static str {
    match source {
        CredentialSource::Environment => "environment",
        CredentialSource::Bundle => "PLEB_CREDENTIALS bundle",
        CredentialSource::Keychain => "keychain",
        CredentialSource::File => "file",
    }
}

pub(crate) fn format_agent_identity_summary(status: &auth::AgentIdentityStatus) -> String {
    let mode = if !status.web_bot_auth_enabled {
        "disabled (--no-web-bot-auth)"
    } else if status.jwk_configured && status.agent_configured {
        "configured"
    } else if status.jwk_configured || status.agent_configured {
        "incomplete"
    } else {
        "not configured"
    };
    let mut summary = mode.to_string();
    if let Some(ref keyid) = status.keyid {
        summary.push_str(&format!(" (keyid: {keyid})"));
    }
    if let Some(ref err) = status.status_error {
        summary.push_str(&format!(" | error: {err}"));
    }
    summary
}

pub(crate) fn format_cdp_access_summary(status: &auth::CdpAccessStatus) -> String {
    let mut summary = if status.configured {
        match status.access_host.as_deref() {
            Some(host) => format!("configured (host: {host})"),
            None => "configured".to_string(),
        }
    } else if status.client_id_configured
        || status.client_secret_configured
        || status.host_configured
    {
        "incomplete".to_string()
    } else {
        "not configured".to_string()
    };
    if let Some(ref err) = status.status_error {
        summary.push_str(&format!(" | error: {err}"));
    }
    summary
}

/// Walks the user through each search provider: where to get a key, a hidden prompt, storage,
/// and one verification query.
pub(crate) struct AuthSetupOptions {
    /// Search providers to ask about; empty means all of them.
    pub(crate) providers: Vec<CredentialProvider>,
    pub(crate) dialog: bool,
    pub(crate) decline: bool,
}

pub(crate) async fn run_auth_setup(
    config: RuntimeConfig,
    options: AuthSetupOptions,
    json: bool,
) -> Result<ExitCode, CliError> {
    let state_dir = config.state_dir.clone();
    if options.decline {
        search::decline_search_keys(&state_dir)
            .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
        if json {
            print_json(&serde_json::json!({ "declined": true }))?;
        } else {
            eprintln!(
                "Recorded: no search keys. pleb searches DuckDuckGo; run `pleb auth setup` any time to add keys."
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(other) = options
        .providers
        .iter()
        .find(|provider| !provider.is_search_provider())
    {
        return Err(CliError::invalid_input(format!(
            "{0} is not a search provider; store it with `pleb auth set {0}`",
            other.as_str()
        )));
    }
    let use_dialog = !std::io::stdin().is_terminal();
    if use_dialog && !options.dialog {
        return Err(CliError::invalid_input(
            "pleb auth setup needs an interactive terminal; pass --dialog to ask through a secure dialog, or pipe each key into `pleb auth set <provider> --stdin`",
        ));
    }
    let selected = |provider: &CredentialProvider| {
        options.providers.is_empty() || options.providers.contains(provider)
    };
    let configured = auth::resolve_credentials(&state_dir, CredentialProvider::SEARCH_PROVIDERS)
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
    let ctx = RuntimeContext::new(config)
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::ContextError, e))?;
    eprintln!(
        "Search provider setup. Without any key, pleb searches DuckDuckGo. Keys are read without echo; press Enter to skip a provider."
    );
    let mut stored = Vec::new();
    let mut verified = Vec::new();
    let mut failed = Vec::new();
    let mut skipped = Vec::new();
    for &provider in CredentialProvider::SEARCH_PROVIDERS
        .iter()
        .filter(|provider| selected(provider))
    {
        let guide = search::provider_guide(provider).expect("search providers have a guide");
        eprintln!(
            "\n{}: {}\n  {}: {}",
            provider.as_str(),
            guide.role,
            guide.obtain_label,
            guide.obtain_url
        );
        if let Some(existing) = configured.get(&provider) {
            eprintln!(
                "  Already configured ({}); skipping. Replace it with `pleb auth set {}`.",
                credential_source_label(existing.source),
                provider.as_str()
            );
            continue;
        }
        let mut buf = if use_dialog {
            read_hidden_dialog_line(&format!(
                "Enter {} for pleb search ({}).\n\n{}\n{}: {}\n\npleb stores it locally and never prints it. Choose Skip to leave this provider out.",
                provider.as_str(),
                provider.env_var(),
                guide.role,
                guide.obtain_label,
                guide.obtain_url
            ))?
        } else {
            read_hidden_tty_line(&format!(
                "  Enter {} ({}), or press Enter to skip: ",
                provider.as_str(),
                provider.env_var()
            ))?
        };
        if buf.trim_ascii().is_empty() {
            auth::zeroize_bytes(&mut buf);
            skipped.push(provider.as_str());
            eprintln!("  Skipped.");
            continue;
        }
        let secret = validate_secret_input(provider, &mut buf)?;
        let source = auth::set_credential(
            &state_dir,
            provider,
            secret.as_str(),
            auth::CredentialStorage::Auto,
        )
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
        drop(secret);
        search::clear_provider_cooldown(&state_dir, provider)
            .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
        stored.push(provider.as_str());
        eprintln!(
            "  Stored ({}). Verifying with one query...",
            credential_source_label(source)
        );
        match search::verify_provider(&ctx, provider).await {
            Ok(count) => {
                verified.push(provider.as_str());
                eprintln!("  Verified: the test query returned {count} result(s).");
            }
            Err(err) => {
                failed.push(provider.as_str());
                eprintln!(
                    "  Verification failed: {err:#}\n  The key stays stored; correct it with `pleb auth set {0}` or delete it with `pleb auth remove {0}`.",
                    provider.as_str()
                );
            }
        }
    }
    eprintln!(
        "\nAgents in a local sandbox should call the pleb MCP tools, which read these keys outside the sandbox. For containers and cloud agents, `pleb auth export` packs the keys into one {} secret.",
        auth::bundle::BUNDLE_ENV
    );
    if json {
        print_json(&serde_json::json!({
            "stored": stored,
            "skipped": skipped,
            "verified": verified,
            "verification_failed": failed,
        }))?;
    }
    if failed.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Err(CliError::runtime(
            CliRuntimeErrorKind::AuthError,
            format!("verification failed for: {}", failed.join(", ")),
        ))
    }
}

pub(crate) fn print_auth_statuses(statuses: &AuthStatusJson) {
    for (provider, status) in &statuses.search_providers {
        let mut line = if status.configured {
            let source = status
                .source
                .map(credential_source_label)
                .unwrap_or("configured");
            format!("{provider}: configured ({source})")
        } else {
            format!("{provider}: not configured")
        };
        if status.month_requests > 0 {
            line.push_str(&format!(" | month_requests: {}", status.month_requests));
        }
        if status.cooldown_remaining_secs > 0 {
            line.push_str(&format!(" | cooldown: {}s", status.cooldown_remaining_secs));
        }
        if let Some(code) = status.last_error_status {
            line.push_str(&format!(" | last_error: HTTP {code}"));
        }
        if status.budget.is_some() {
            line.push_str(&format!(
                " | budget: {}",
                format_budget_status(status.budget.as_ref())
            ));
        }
        println!("{line}");
    }
    println!(
        "web-bot-auth: {}",
        format_agent_identity_summary(&statuses.agent_identity)
    );
    println!(
        "cdp-access: {}",
        format_cdp_access_summary(&statuses.cdp_access)
    );
}

/// Arguments of `pleb auth budget`.
pub(crate) struct AuthBudgetRequest {
    pub policy: Option<search::BudgetPolicy>,
    pub provider: Option<CredentialProvider>,
    pub monthly: Option<u64>,
    pub once: Option<u64>,
    pub paid: bool,
    pub free: bool,
    pub clear: bool,
}

/// Declares a budget for one provider, or refreshes usage endpoints and lists every budget.
pub(crate) async fn run_auth_budget(
    config: RuntimeConfig,
    request: AuthBudgetRequest,
    json: bool,
) -> Result<ExitCode, CliError> {
    let state_dir = config.state_dir.clone();
    if let Some(provider) = request.provider {
        if !provider.is_search_provider() || provider == CredentialProvider::Searxng {
            return Err(CliError::invalid_input(format!(
                "{} has no search credits to budget; choose brave, tavily, serper, exa, or firecrawl",
                provider.as_str()
            )));
        }
        let mut declarations = Vec::new();
        if request.clear {
            declarations.push(search::BudgetDeclaration::Clear);
        }
        if let Some(credits) = request.monthly {
            declarations.push(search::BudgetDeclaration::Allowance {
                credits,
                period: search::AllowancePeriod::Monthly,
            });
        }
        if let Some(credits) = request.once {
            declarations.push(search::BudgetDeclaration::Allowance {
                credits,
                period: search::AllowancePeriod::Once,
            });
        }
        if request.paid || request.free {
            declarations.push(search::BudgetDeclaration::Paid(request.paid));
        }
        if declarations.is_empty() {
            return Err(CliError::invalid_input(
                "pass --monthly <credits>, --once <credits>, --paid, --free, or --clear",
            ));
        }
        let entry = search::declare_user_budgets(&state_dir, provider.as_str(), &declarations)
            .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
        if json {
            print_json(&serde_json::json!({
                "provider": provider.as_str(),
                "declared": entry,
            }))?;
        } else {
            match entry {
                Some(budget) => println!("{}: {}", provider.as_str(), format_user_budget(&budget)),
                None => println!("{}: budget declaration removed", provider.as_str()),
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    if let Some(policy) = request.policy {
        search::set_saved_policy(&state_dir, policy)
            .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
    }
    let policy = search::saved_policy(&state_dir);
    let ctx = RuntimeContext::new(config)
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::ContextError, e))?;
    let resolved = auth::resolve_credentials(&state_dir, CredentialProvider::SEARCH_PROVIDERS)
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
    search::refresh_stale_budgets_for_resolved(
        &ctx,
        &search::UsageEndpoints::default(),
        true,
        &resolved,
    )
    .await;
    let statuses = search::search_provider_statuses_from_resolved(&state_dir, &resolved)
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::AuthError, e))?;
    let budgets: BTreeMap<String, Option<search::BudgetStatus>> = statuses
        .into_iter()
        .filter(|(name, status)| {
            name != "searxng" && (status.configured || status.budget.is_some())
        })
        .map(|(name, status)| (name, status.budget))
        .collect();
    if json {
        print_json(&serde_json::json!({
            "policy": policy,
            "providers": budgets,
        }))?;
    } else if budgets.is_empty() {
        println!("policy: {}", policy_label(policy));
        println!("No metered search provider is configured.");
    } else {
        println!("policy: {}", policy_label(policy));
        for (name, budget) in &budgets {
            println!("{name}: {}", format_budget_status(budget.as_ref()));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn policy_label(policy: search::BudgetPolicy) -> &'static str {
    match policy {
        search::BudgetPolicy::Balanced => "balanced",
        search::BudgetPolicy::FreeOnly => "free-only",
        search::BudgetPolicy::Ignore => "ignore",
    }
}

fn format_user_budget(budget: &search::UserBudget) -> String {
    let mut parts = Vec::new();
    match (budget.allowance, budget.period) {
        (Some(credits), Some(search::AllowancePeriod::Monthly)) => {
            parts.push(format!("{credits} credits per UTC month"));
        }
        (Some(credits), Some(search::AllowancePeriod::Once)) => {
            parts.push(format!("one-time pool of {credits} credits"));
        }
        _ => {}
    }
    parts.push(if budget.paid { "paid" } else { "free" }.to_string());
    if budget.builtin {
        parts.push("built-in default".to_string());
    }
    parts.join(", ")
}

pub(crate) fn format_budget_status(budget: Option<&search::BudgetStatus>) -> String {
    let Some(budget) = budget else {
        return "budget unknown (no usage report; declare one with `pleb auth budget <provider> --monthly <credits>`)".to_string();
    };
    let mut parts = Vec::new();
    match (budget.remaining, budget.limit) {
        (Some(remaining), Some(limit)) => parts.push(format!("{remaining}/{limit} credits left")),
        (Some(remaining), None) => parts.push(format!("{remaining} credits left")),
        _ => {}
    }
    parts.push(
        match budget.standing {
            search::BudgetStanding::Unmetered => "unmetered",
            search::BudgetStanding::OnPace => "on pace",
            search::BudgetStanding::Unknown => "unknown",
            search::BudgetStanding::Conserve => "conserved (tried after on-pace providers)",
            search::BudgetStanding::Exhausted => "exhausted (skipped)",
        }
        .to_string(),
    );
    if budget.paid {
        parts.push("paid".to_string());
    }
    if let Some(end) = budget.cycle_end_epoch_secs {
        parts.push(format!("resets {}", search::state::format_rfc3339_utc(end)));
    }
    if let Some(source) = budget.source {
        parts.push(
            match source {
                search::BudgetSource::Header => "from response headers",
                search::BudgetSource::UsageEndpoint => "from usage endpoint",
                search::BudgetSource::User => "declared",
                search::BudgetSource::Default => "pleb's free-tier default",
            }
            .to_string(),
        );
    }
    parts.join(", ")
}
