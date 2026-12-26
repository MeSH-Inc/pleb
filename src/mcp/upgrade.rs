//! In-place upgrade of a long-lived stdio MCP server.
//!
//! When the `pleb` binary is replaced on disk, the running server can no longer start or
//! restart the shared daemon. MCP hosts keep one server for days and rarely relaunch it, so the
//! server replaces its own image with `execve` instead. The PID and the stdio pipes survive, and
//! the host sees no disconnect.
//!
//! The swap happens only between requests: every received message has been handled, every reply
//! has been flushed, and the next message is still unread in the kernel pipe. The new image reads
//! that message itself, so nothing is replayed and only the negotiated protocol is carried over.

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::SUPPORTED_PROTOCOLS;
use crate::context::RuntimeContext;
use crate::daemon::{replacement_executable, ReplacementExecutable, BUILD_ID};

/// `<pid>:<protocol>:<old build id>`. `execve` keeps the PID, so child processes that inherit the variable
/// never mistake it for their own.
const RESUME_ENV: &str = "PLEB_MCP_RESUME";
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long new messages stay unread in the pipe while calls that began before the replacement
/// finish. A `ping` or a cancellation waits too, so this stays well below usual host timeouts.
const HOLD: Duration = Duration::from_secs(20);
/// Wait per message once `HOLD` is spent. A host may send its next request just before the
/// previous reply is counted as flushed.
const IDLE_GRACE: Duration = Duration::from_millis(250);

/// Progress of one session, shared by its reader, dispatcher and writer.
#[derive(Default)]
pub(super) struct Progress {
    handled: AtomicUsize,
    replies_queued: AtomicUsize,
    replies_written: AtomicUsize,
    protocol: Mutex<Option<&'static str>>,
}

impl Progress {
    /// Records that the first `handled` messages have no active or queued work left.
    pub(super) fn mark_handled(&self, handled: usize, protocol: Option<&'static str>) {
        *self.protocol.lock().unwrap_or_else(|e| e.into_inner()) = protocol;
        self.handled.store(handled, Ordering::Release);
    }

    pub(super) fn reply_queued(&self) {
        self.replies_queued.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn reply_written(&self) {
        self.replies_written.fetch_add(1, Ordering::AcqRel);
    }

    fn is_idle(&self, received: usize) -> bool {
        // `handled` first: once it equals `received`, no further reply can be queued.
        self.handled.load(Ordering::Acquire) == received
            && self.replies_queued.load(Ordering::Acquire)
                == self.replies_written.load(Ordering::Acquire)
    }

    fn wait_idle(&self, received: usize, deadline: Instant) -> bool {
        while !self.is_idle(received) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }
}

pub(super) struct Upgrader {
    ctx: Arc<RuntimeContext>,
    runtime: tokio::runtime::Handle,
    progress: Arc<Progress>,
    /// A replacement that did not start. It is not tried again until the file changes.
    rejected: Option<ReplacementExecutable>,
    /// The replacement that new messages are held for, and when the hold ends.
    hold: Option<(ReplacementExecutable, Instant)>,
}

impl Upgrader {
    pub(super) fn new(ctx: Arc<RuntimeContext>, progress: Arc<Progress>) -> Self {
        Self {
            ctx,
            runtime: tokio::runtime::Handle::current(),
            progress,
            rejected: None,
            hold: None,
        }
    }

    /// Blocks until stdin has input, then switches to a replaced binary if there is one.
    /// Call only while no input is buffered in this process. Returns when the caller should
    /// read stdin itself.
    pub(super) fn before_read(&mut self, received: usize) {
        if !wait_for_input() {
            return;
        }
        let Some(replacement) = replacement_executable() else {
            return;
        };
        if self.rejected.as_ref() == Some(&replacement) {
            return;
        }
        // Check the replacement once, before any hold, so a broken one never delays messages.
        let checked = matches!(&self.hold, Some((held, _)) if *held == replacement);
        if !checked {
            if let Err(reason) = probe(&replacement) {
                crate::log::warn!(
                    "pleb binary was replaced on disk, but {} did not start ({reason}); continuing with the running version",
                    replacement.path.display()
                );
                self.rejected = Some(replacement);
                return;
            }
        }
        let deadline = self.hold_deadline(&replacement);
        if !self.wait_ready_to_exec(received, deadline) {
            return;
        }
        if replacement_executable().as_ref() != Some(&replacement) {
            // Replaced again or removed during the hold. The next message looks again.
            return;
        }
        if let Some(renderer) = self.ctx.cdp_renderer() {
            self.runtime.block_on(renderer.drain());
        }
        // Shut down and reap any direct in-process CEF renderer before `execve`
        // so the replacement image never inherits an orphaned/zombie browser child.
        self.runtime.block_on(self.ctx.cef.shutdown_direct());
        let protocol = *self
            .progress
            .protocol
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut command = same_invocation(&replacement);
        command.env(
            RESUME_ENV,
            format!(
                "{}:{}:{BUILD_ID}",
                std::process::id(),
                protocol.unwrap_or_default()
            ),
        );
        let err = command.exec();
        crate::log::warn!(
            "could not switch to the replaced pleb binary {}: {err}",
            replacement.path.display()
        );
        self.rejected = Some(replacement);
    }

    pub(super) fn wait_ready_to_exec(&self, received: usize, deadline: Instant) -> bool {
        loop {
            if !self.progress.wait_idle(received, deadline) {
                return false;
            }
            if !self.ctx.wait_background_idle(deadline) {
                return false;
            }
            if self.progress.is_idle(received) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
        }
    }

    fn hold_deadline(&mut self, replacement: &ReplacementExecutable) -> Instant {
        let now = Instant::now();
        match &self.hold {
            Some((held, until)) if held == replacement => (*until).max(now + IDLE_GRACE),
            _ => {
                self.hold = Some((replacement.clone(), now + HOLD));
                now + HOLD
            }
        }
    }
}

/// The protocol negotiated before this process switched binaries, if it did.
pub(super) fn resumed_protocol() -> Option<&'static str> {
    let raw = std::env::var(RESUME_ENV).ok()?;
    let (protocol, old_build) = parse_resume(&raw, std::process::id())?;
    crate::log::info!(
        "switched to the replaced pleb binary without a restart (build {old_build} -> {BUILD_ID})"
    );
    protocol
}

fn parse_resume(raw: &str, pid: u32) -> Option<(Option<&'static str>, &str)> {
    let mut fields = raw.splitn(3, ':');
    if fields.next()?.parse() != Ok(pid) {
        return None;
    }
    let protocol = fields.next()?;
    let negotiated = SUPPORTED_PROTOCOLS
        .iter()
        .copied()
        .find(|known| *known == protocol);
    Some((negotiated, fields.next().unwrap_or("unknown")))
}

/// Returns true once unread bytes are available, false on EOF or when that is unknown.
fn wait_for_input() -> bool {
    let mut fd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `fd` is one valid `pollfd` for the duration of the call.
        let ready = unsafe { libc::poll(&mut fd, 1, -1) };
        if ready >= 0 {
            break;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
    let mut unread: libc::c_int = 0;
    // SAFETY: `FIONREAD` writes one `c_int` through the pointer.
    let status = unsafe { libc::ioctl(libc::STDIN_FILENO, libc::FIONREAD, &mut unread) };
    status == 0 && unread > 0
}

fn same_invocation(replacement: &ReplacementExecutable) -> Command {
    let mut args = std::env::args_os();
    let mut command = Command::new(&replacement.path);
    if let Some(arg0) = args.next() {
        command.arg0(arg0);
    }
    command.args(args);
    command
}

/// Checks that the replacement starts and still accepts this server's arguments. A failed
/// `execve` target would otherwise end the host's session.
fn probe(replacement: &ReplacementExecutable) -> Result<(), String> {
    let mut child = same_invocation(replacement)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| err.to_string())?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(status.to_string()),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            outcome => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match outcome {
                    Err(err) => err.to_string(),
                    _ => format!("no exit within {}s", PROBE_TIMEOUT.as_secs()),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_requires_every_message_handled_and_every_reply_written() {
        let progress = Progress::default();
        assert!(progress.is_idle(0));
        assert!(!progress.is_idle(1), "a received message is still queued");
        progress.reply_queued();
        progress.mark_handled(1, Some("2025-11-25"));
        assert!(!progress.is_idle(1), "the reply is not flushed yet");
        progress.reply_written();
        assert!(progress.is_idle(1));
    }

    #[test]
    fn resume_state_belongs_to_one_process_and_a_known_protocol() {
        assert_eq!(
            parse_resume("42:2025-06-18:abc", 42),
            Some((Some("2025-06-18"), "abc"))
        );
        assert_eq!(parse_resume("42::abc", 42), Some((None, "abc")));
        assert_eq!(parse_resume("42:2099-01-01", 42), Some((None, "unknown")));
        assert_eq!(parse_resume("42:2025-06-18:abc", 43), None);
        assert_eq!(parse_resume("garbage", 42), None);
    }

    #[tokio::test]
    async fn upgrader_waits_for_tracked_blocking_commit_after_progress_is_idle() {
        use std::sync::atomic::AtomicBool;
        let dir = std::path::PathBuf::from(format!("/tmp/pleb-t-{}-conc7", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = Arc::new(
            RuntimeContext::new(crate::runtime::RuntimeConfig {
                state_dir: dir.clone(),
                use_daemon: false,
                ..Default::default()
            })
            .unwrap(),
        );
        let progress = Arc::new(Progress::default());
        progress.reply_queued();
        progress.mark_handled(1, Some("2025-11-25"));
        progress.reply_written();
        assert!(progress.is_idle(1));

        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let dir_c = dir.clone();

        // Simulate a canceled MCP request whose detached stats compaction is still mid-commit.
        let handle = ctx.spawn_blocking_tracked(move || {
            crate::stats::record_event_at(
                &dir_c,
                crate::stats::StatsEvent::Evidence {
                    surface: crate::surface::CallerSurface::Mcp,
                    op: crate::stats::EvidenceOpKind::Capture,
                    ok: true,
                },
                crate::calendar::now_unix_secs(),
            );
            entered_c.wait();
            release_c.wait();
            let _ = crate::stats::storage::compact_blocking(&dir_c);
        });
        drop(handle);
        entered.wait();

        let upgrader = Upgrader::new(Arc::clone(&ctx), Arc::clone(&progress));
        let ready = Arc::new(AtomicBool::new(false));
        let ready_c = Arc::clone(&ready);
        let waiter = std::thread::spawn(move || {
            let ok = upgrader.wait_ready_to_exec(1, Instant::now() + Duration::from_secs(5));
            ready_c.store(ok, Ordering::Release);
            ok
        });

        std::thread::sleep(Duration::from_millis(120));
        assert!(
            !ready.load(Ordering::Acquire),
            "Upgrader must NOT proceed to execve while tracked blocking commit is running"
        );

        release.wait();
        assert!(waiter.join().unwrap());
        assert!(ready.load(Ordering::Acquire));
        assert!(!dir.join("stats/journal.jsonl").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
