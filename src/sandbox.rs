//! OS-level sandbox for the agent's shell subprocess (Linux only).
//!
//! A plain in-process path check is not a security boundary: the model can run
//! `python -c "open('/etc/passwd').read()"` and walk straight around it.  The
//! only reliable way to confine a shell (and every program it spawns) is a
//! kernel-enforced sandbox.  On Linux we use Landlock: an unprivileged LSM that
//! restricts filesystem access for a process and all its descendants, and
//! whose rules cannot be lifted once applied.
//!
//! ## How it is applied — self re-exec
//!
//! Installing Landlock in a `pre_exec` hook is risky because that runs in a
//! forked child of a multithreaded Tokio process, where opening files /
//! allocating memory can deadlock.  Instead the shell tool spawns **this same
//! binary** with a hidden `__rcode_sandbox_exec` subcommand.  That helper is a
//! fresh single-threaded process: it builds the ruleset, calls
//! `restrict_self()`, then `exec()`s the real shell.  Landlock rules survive
//! exec and are inherited by every descendant, so the shell and anything it
//! launches stay confined.  stdout/stderr pipes pass through the exec, so
//! live tool output still works.
//!
//! Policy (deny by default — anything without a matching rule is blocked):
//!   * `workspace` (the session's own root): full access (read/write/exec/mkdir/…).
//!   * System read-only roots (`/bin`, `/usr`, `/lib`, `/etc`, …): read + execute,
//!     so interpreters, toolchains and shared libs load, but cannot be modified.
//!   * Everything else — other users' workspaces under /tmp, `~/.rcode`
//!     config/keys, `/root`, etc.: no rule ⇒ denied.
//!
//! `RCODE_SANDBOX` controls the sandbox mode (see [`SandboxMode`]):
//!
//! * unset (default) — **fallback**: try Landlock; on an unsupported kernel
//!   (Linux < 5.13 or LSM disabled), log a warning and run the shell without
//!   confinement instead of failing every command.  On a kernel that *does*
//!   support Landlock, confinement is applied normally.
//! * `on` — **fail-closed**: require Landlock; refuse to run the shell at all
//!   if it cannot be enforced.  Use this when you want to guarantee isolation
//!   and would rather see an error than run unprotected.
//! * `off` — never attempt confinement.
//!
//! We never silently drop isolation: falling back to unprotected always prints
//! a warning line to stderr.

use std::ffi::{OsStr, OsString};
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

/// Environment override controlling the sandbox.
///
/// * unset (default) → `Fallback`: try Landlock; on an unsupported kernel,
///   log a warning and run the shell without confinement instead of failing.
/// * `on` / `1`       → `On`:      require Landlock, refuse to run a shell
///   unprotected (fail-closed, for machines where you need guaranteed isolation).
/// * `off` / `0` / `false` / `no` → `Off`: never apply Landlock.
pub const DISABLE_ENV: &str = "RCODE_SANDBOX";
/// Hidden subcommand used for the self re-exec helper.
const HELPER_SUBCMD: &str = "__rcode_sandbox_exec";

/// Effective sandbox mode resolved from [`DISABLE_ENV`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    /// Require Landlock; refuse the shell if it cannot be enforced.
    On,
    /// Try Landlock, fall back to no sandbox if the kernel can't enforce it.
    Fallback,
    /// Never apply Landlock.
    Off,
}

impl SandboxMode {
    fn from_env() -> Self {
        match std::env::var(DISABLE_ENV).ok().as_deref() {
            Some("on") | Some("1") => SandboxMode::On,
            Some("0") | Some("off") | Some("false") | Some("no") => SandboxMode::Off,
            _ => SandboxMode::Fallback,
        }
    }
}

/// Whether the shell should be routed through the Landlock helper.  True for
/// both [`SandboxMode::On`] and [`SandboxMode::Fallback`] — in Fallback mode we
/// still *attempt* confinement inside the helper and only degrade to a plain
/// exec if the kernel can't enforce Landlock.  Only [`SandboxMode::Off`] skips
/// the helper entirely.
pub fn enabled() -> bool {
    #[cfg(target_os = "linux")]
    {
        !matches!(SandboxMode::from_env(), SandboxMode::Off)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false // Windows is a dev/test target; Landlock is Linux-only.
    }
}

/// Human-readable one-liner for logs / the capabilities panel.
pub fn status_line() -> &'static str {
    match () {
        #[cfg(target_os = "linux")]
        () if SandboxMode::from_env() == SandboxMode::Fallback => {
            "Landlock 默认 fallback 模式：内核支持时自动隔离，不支持时降级为无沙箱继续执行"
        }
        () if enabled() => "Landlock 已启用（RCODE_SANDBOX=on）：shell 子进程被限制在工作区内",
        _ => "Landlock 未启用（RCODE_SANDBOX=off）",
    }
}

/// If this process was launched as the sandbox helper, confine it and exec the
/// real shell; that path never returns.  Returns `false` for a normal rcode
/// startup so `main` can proceed.
///
/// Call this at the very top of `main`, before the Tokio runtime is built.
#[cfg(target_os = "linux")]
pub fn maybe_run_helper() -> bool {
    let mut args = std::env::args_os();
    let _exe = args.next();
    if !args.next().is_some_and(|a| a == OsString::from(HELPER_SUBCMD)) {
        return false;
    }
    let workspace_os = args
        .next()
        .expect("sandbox helper: missing workspace argument");
    let _sep = args.next(); // "--" separator
    let program = args
        .next()
        .expect("sandbox helper: missing program argument");
    let rest: Vec<OsString> = args.collect();

    let workspace = PathBuf::from(&workspace_os);
    if let Err(e) = apply(&workspace) {
        if SandboxMode::from_env() == SandboxMode::Fallback {
            // Fallback mode: log and continue without confinement.  The shell
            // runs unprotected — callers accepted this trade-off explicitly.
            eprintln!(
                "rcode sandbox: WARN Landlock 不可用（{e}），已降级为无沙箱模式继续执行"
            );
        } else {
            eprintln!("rcode sandbox: 无法应用 Landlock: {e}");
            eprintln!(
                "rcode sandbox: 拒绝在无沙箱状态下执行 shell。如需自动降级，请设置 {DISABLE_ENV}=fallback；如需直接关闭隔离，请设置 {DISABLE_ENV}=off。"
            );
            std::process::exit(78); // EX_CONFIG
        }
    }

    // Redirect temporary files into the workspace. /tmp itself cannot be
    // granted write access (that would expose sibling users' workspaces), so
    // tools that honour TMPDIR (python tempfile, node, most build tools) must
    // be pointed at our own writable area.
    let tmp = workspace.join(".rcode-tmp");
    let _ = std::fs::create_dir_all(&tmp);

    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(&program)
        .args(&rest)
        .current_dir(&workspace)
        .env("TMPDIR", &tmp)
        .env("TMP", &tmp)
        .env("TEMP", &tmp)
        .exec();
    // exec only returns on failure.
    eprintln!(
        "rcode sandbox: 无法执行 shell {:?}: {err}",
        Path::new(&program)
    );
    std::process::exit(127);
}

#[cfg(not(target_os = "linux"))]
pub fn maybe_run_helper() -> bool {
    false
}

/// Build the process command that launches the shell with `args`.
///
/// * Linux + sandbox on: spawn this binary with the hidden helper subcommand;
///   the helper confines itself then execs `program`.  `workspace` is passed
///   through so the helper can derive the allow-list from the same root.
/// * Otherwise: spawn `program` directly (no OS sandbox available).
///
/// No stdio/cwd is configured here — the caller sets those and they pass
/// through the exec unchanged.
pub fn shell_command<I, S>(program: &Path, args: I, workspace: &Path) -> std::process::Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let argv: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_os_string()).collect();
    #[cfg(target_os = "linux")]
    if enabled() {
        let exe = std::env::current_exe().unwrap_or_else(|_| program.to_path_buf());
        let mut cmd = std::process::Command::new(exe);
        cmd.arg(HELPER_SUBCMD)
            .arg(workspace)
            .arg("--")
            .arg(program);
        for a in &argv {
            cmd.arg(a);
        }
        return cmd;
    }
    let _ = workspace;
    let mut cmd = std::process::Command::new(program);
    for a in &argv {
        cmd.arg(a);
    }
    cmd
}

/// Install the Landlock ruleset on the current (helper) process.
#[cfg(target_os = "linux")]
fn apply(workspace: &Path) -> Result<(), String> {
    use landlock::{
        Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus, ABI,
    };

    let abi = ABI::V6;
    let access_all = AccessFs::from_all(abi);
    let access_ro = AccessFs::from_read(abi);

    let ws = workspace
        .canonicalize()
        .map_err(|e| format!("无法规范化工作区 {}: {e}", workspace.display()))?;

    let ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(access_all)
        .map_err(|e| format!("landlock handle_access 失败: {e}"))?
        .create()
        .map_err(|e| format!("landlock create 失败（内核可能过旧）: {e}"))?;

    let mut ruleset = ruleset
        .add_rule(PathBeneath::new(
            PathFd::new(&ws).map_err(|e| format!("打开工作区失败: {e}"))?,
            access_all,
        ))
        .map_err(|e| format!("landlock 添加工作区规则失败: {e}"))?;

    for root in [
        "/bin", "/usr", "/lib", "/lib64", "/lib32", "/sbin", "/opt", "/etc", "/boot", "/proc",
        "/sys", "/dev",
    ] {
        let p = Path::new(root);
        if !p.exists() {
            continue;
        }
        match PathFd::new(p) {
            Ok(fd) => {
                ruleset = ruleset
                    .add_rule(PathBeneath::new(fd, access_ro))
                    .map_err(|e| format!("landlock 添加只读规则 {root} 失败: {e}"))?;
            }
            Err(e) => tracing::debug!("skip landlock read-only root {root}: {e}"),
        }
    }

    let status = ruleset
        .restrict_self()
        .map_err(|e| format!("landlock restrict_self 失败: {e}"))?;

    match status.ruleset {
        RulesetStatus::FullyEnforced | RulesetStatus::PartiallyEnforced => Ok(()),
        RulesetStatus::NotEnforced => Err(
            "当前内核未强制执行 Landlock（需要 Linux 5.13+ 且内核配置开启）".into(),
        ),
    }
}
