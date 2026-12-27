#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use anyhow::Context;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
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

macro_rules! define_linux_seccomp_allowlist {
    ($name:ident, $arch:literal, [ $( ($nr:expr, $sys:ident) ),+ $(,)? ]) => {
        const $name: &[u32] = &[ $( $nr ),+ ];
        #[cfg(all(target_os = "linux", target_arch = $arch))]
        const _: () = {
            $( assert!($nr == libc::$sys as u32); )+
        };
    };
}

// Tight post-stdin Linux `x86_64` syscall allowlist for pure-safe in-memory PDF extraction.
// Closes `io_uring_*`, path opens/mutations (`open*`, `truncate`, `fchmodat`, `fchownat`,
// `utimensat`, `mknodat`, `rmdir`, `*setxattr`), `kill`/`tkill`/`tgkill`, sockets, `exec*`,
// process creation, and unknown future syscalls by construction.
define_linux_seccomp_allowlist!(
    LINUX_X86_64_ALLOWED_SYSCALLS,
    "x86_64",
    [
        (1, SYS_write),
        (3, SYS_close),
        (5, SYS_fstat), // fd-only, no path
        (8, SYS_lseek),
        (9, SYS_mmap),
        (10, SYS_mprotect),
        (11, SYS_munmap),
        (12, SYS_brk),
        (13, SYS_rt_sigaction),
        (14, SYS_rt_sigprocmask),
        (15, SYS_rt_sigreturn),
        (20, SYS_writev),
        (24, SYS_sched_yield),
        (25, SYS_mremap),
        (28, SYS_madvise),
        (39, SYS_getpid),
        (60, SYS_exit),
        (96, SYS_gettimeofday),
        (131, SYS_sigaltstack),
        (186, SYS_gettid),
        (202, SYS_futex),
        (219, SYS_restart_syscall),
        (228, SYS_clock_gettime),
        (231, SYS_exit_group),
        (318, SYS_getrandom),
    ]
);

// Tight post-stdin Linux `aarch64` syscall allowlist matching `LINUX_X86_64_ALLOWED_SYSCALLS`.
define_linux_seccomp_allowlist!(
    LINUX_AARCH64_ALLOWED_SYSCALLS,
    "aarch64",
    [
        (57, SYS_close),
        (62, SYS_lseek),
        (64, SYS_write),
        (66, SYS_writev),
        (80, SYS_fstat), // fd-only, no path
        (93, SYS_exit),
        (94, SYS_exit_group),
        (98, SYS_futex),
        (113, SYS_clock_gettime),
        (124, SYS_sched_yield),
        (128, SYS_restart_syscall),
        (132, SYS_sigaltstack),
        (134, SYS_rt_sigaction),
        (135, SYS_rt_sigprocmask),
        (139, SYS_rt_sigreturn),
        (169, SYS_gettimeofday),
        (172, SYS_getpid),
        (178, SYS_gettid),
        (214, SYS_brk),
        (215, SYS_munmap),
        (216, SYS_mremap),
        (222, SYS_mmap),
        (226, SYS_mprotect),
        (233, SYS_madvise),
        (278, SYS_getrandom),
    ]
);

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
fn close_non_stdio_fds_and_chdir_root() -> Result<()> {
    // SAFETY: static NUL-terminated path literal passed to chdir(2).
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

    // SAFETY: closes inherited stdin (fd 0) inside the single-threaded worker.
    unsafe {
        let _ = libc::close(0);
    }

    if let Some(fds) = open_fds {
        for fd in fds {
            // SAFETY: closes inherited non-stdio fd (> 2) inside the worker.
            unsafe {
                let _ = libc::close(fd);
            }
        }
    } else {
        // SAFETY: `libc::rlimit` is plain integers; valid mutable pointer passed to getrlimit(2).
        let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
        let max_fd = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0 {
            lim.rlim_cur.min(4096) as libc::c_int
        } else {
            1024
        };
        for fd in 3..max_fd {
            // SAFETY: closes inherited non-stdio fd (> 2) inside the worker.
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
        // SAFETY: valid `libc::rlimit` pointer passed to setrlimit(2).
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
    // SAFETY: dlsym resolves libSystem Seatbelt symbols matching Apple's C ABI signatures;
    // `kSBXProfilePureComputation` is a static NUL-terminated C char array.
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
    // SAFETY: dlsym resolves `sandbox_check` with Apple's C ABI signature.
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
    // SAFETY: `profile_ptr` is a valid NUL-terminated static profile name and `errbuf` is out-initialized.
    let rc = unsafe { sandbox_init(profile_ptr, SANDBOX_NAMED, &mut errbuf) };
    if !errbuf.is_null() {
        // SAFETY: `errbuf` is non-null and was allocated by `sandbox_init`.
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

    // SAFETY: `PR_GET_SECCOMP`, `PR_SET_NO_NEW_PRIVS`, and `SECCOMP_SET_MODE_FILTER` pass
    // validated arguments and a live `SockFprog` referencing `filter` for the syscall duration.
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
pub(super) fn apply_worker_post_stdin_sandbox() -> Result<PdfSandboxPosture> {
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
}

/// Host capability prediction only. No worker runs here and both flags are forecasts.
/// Use [super::measure_pdf_worker_sandbox] for confirmation from a supervised worker.
pub fn probe_pdf_worker_sandbox_status() -> PdfSandboxStatus {
    #[cfg(target_os = "macos")]
    {
        if resolve_macos_sandbox_fns().is_none() {
            return PdfSandboxStatus {
                posture: PdfSandboxPosture::RlimitOnly,
                kernel_enforced: false,
                rlimits_enforced: true,
                detail: "macOS sandbox_init symbol unavailable; Layer 1 POSIX containment (chdir /, FD closure, zero rlimits) expected; Mach IPC unrestricted".to_string(),
            };
        }
        if is_already_macos_sandboxed() {
            return PdfSandboxStatus {
                posture: PdfSandboxPosture::RlimitOnly,
                kernel_enforced: false,
                rlimits_enforced: true,
                detail: "outer macOS sandbox already active (nested sandbox_init unavailable); Layer 1 POSIX containment (chdir /, FD closure, zero rlimits) expected".to_string(),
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
        // SAFETY: read-only `PR_GET_SECCOMP` query takes no pointers.
        let pr = unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) };
        if pr < 0 {
            return PdfSandboxStatus {
                posture: PdfSandboxPosture::DegradedEnosys,
                kernel_enforced: false,
                rlimits_enforced: true,
                detail: "Linux kernel or runtime lacks seccomp support (PR_GET_SECCOMP unavailable); expect Layer 1 POSIX containment (chdir /, FD closure, zero rlimits)".to_string(),
            };
        }
        // Non-mutating probe with a NULL filter pointer: returns EACCES/EFAULT when
        // seccomp(2) is wired up, or ENOSYS when disabled/blocked by the kernel/container.
        // SAFETY: non-mutating seccomp(2) probe with a NULL filter pointer.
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
                detail: "Linux seccomp(2) returned ENOSYS; expect Layer 1 POSIX containment (chdir /, FD closure, zero rlimits)".to_string(),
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
}

/// Test-only hook exercising Layer 1 POSIX resource containment independently of Layer 2 MAC/seccomp.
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

pub(super) fn apply_worker_rlimits() {
    // SAFETY: valid `libc::rlimit` pointers passed to setrlimit(2).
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
