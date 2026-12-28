//! Wraps every rpi built-in tool with:
//!   * a human approval gate (Web UI resolves it),
//!   * cancellation awareness (`Agent::abort()` / pending approvals rejected),
//!   * before/after file snapshots that produce diff events,
//!   * partial-result forwarding into the event stream.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolExecutionMode, ToolResultPartial};
use rpi_ai::Tool;
use rpi_ai::types::Schema;
use rpi_tools::{
    ExecutionEnv, ExecutionToolContext, MutatingEnv, OsExecutionEnv, create_read_tool,
    create_write_tool,
};
#[cfg(windows)]
use base64::Engine as _;
use rpi_agent::types::TextContentOrImage;
use rpi_ai::types::{ConstrainedSamplingConfig, ConstrainedStrictness};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::edit_tool::RcodeEditTool;
use crate::events::{SharedApprovals, SharedBus};
use crate::workspace::{diff_payload, resolve_agent_path, safe_join};
use crate::agent::lookup_tools::{create_find_tool, create_grep_tool, create_ls_tool};
use crate::agent::search_tools::{SearchConfig, web_tools};

#[derive(Clone)]
pub struct ToolRuntime {
    pub bus: SharedBus,
    pub approvals: SharedApprovals,
    pub workspace: PathBuf,
    pub auto_approve: Arc<AtomicBool>,
    /// Tiered compaction (L0 / CCR): when set, a tool result at or above
    /// `min_tokens` is stored and replaced by a pointer as soon as it lands.
    pub unload: Option<UnloadHook>,
    /// Global HTTP(S) proxy settings for the keyless web tools; empty means
    /// reqwest's environment default.
    pub proxy_url: String,
    pub https_proxy: String,
}

/// Where and when oversized tool results are unloaded (`agent/unload.rs`).
#[derive(Clone)]
pub struct UnloadHook {
    pub store: Arc<crate::store::WorkspaceDb>,
    pub session_id: String,
    pub min_tokens: u64,
    pub inline_tokens: u64,
    /// Next transcript index the result will occupy (only used to mint the
    /// pointer ref; kept unique per tool call).
    pub position: Arc<AtomicU64>,
}

fn needs_approval(name: &str) -> bool {
    matches!(name, "bash" | "powershell" | "cmd" | "shell" | "write" | "edit")
}

fn approval_reason(name: &str) -> &'static str {
    match name {
        "bash" | "powershell" | "cmd" | "shell" => "执行命令",
        "write" => "写入/覆盖文件",
        "edit" => "修改文件",
        _ => "敏感操作",
    }
}

/// The shell exposed to the agent is platform-dependent:
///   * Linux  — bash, degrading to sh for minimal containers without bash;
///   * Windows — PowerShell, degrading to CMD/DOS on old systems without it.
#[allow(dead_code)] // Bash/Sh are only constructed on non-Windows builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Sh,
    PowerShell,
    Cmd,
}

impl ShellKind {
    pub fn tool_name(self) -> &'static str {
        match self {
            ShellKind::Bash | ShellKind::Sh => "bash",
            ShellKind::PowerShell => "powershell",
            ShellKind::Cmd => "cmd",
        }
    }

    pub fn demo_command(self) -> &'static str {
        match self {
            ShellKind::Bash | ShellKind::Sh => "echo 'rcode: agent run finished'",
            ShellKind::PowerShell => "Write-Output 'rcode: agent run finished'",
            ShellKind::Cmd => "echo rcode: agent run finished",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ShellKind::Bash => "bash",
            ShellKind::Sh => "sh",
            ShellKind::PowerShell => "PowerShell",
            ShellKind::Cmd => "CMD/DOS",
        }
    }

    /// Appended to the system prompt so a real model picks the right tool and
    /// the right command syntax for this host.
    pub fn hint(self) -> &'static str {
        // The sandbox note is inlined into each literal to keep &'static str.
        match self {
            ShellKind::Bash => concat!(
                "The command tool is `bash`; use POSIX shell syntax.",
                " The command's working directory is the workspace root and the process is sandboxed to it: use relative paths for your files (e.g. `script.py`), never '/workspace/...' or absolute home paths. Reads/writes outside the workspace are blocked by the OS."
            ),
            ShellKind::Sh => concat!(
                "The command tool is named `bash` but runs /bin/sh; use POSIX sh syntax only, no bash-specific features.",
                " The command's working directory is the workspace root and the process is sandboxed to it: use relative paths for your files (e.g. `script.py`), never '/workspace/...' or absolute home paths. Reads/writes outside the workspace are blocked by the OS."
            ),
            ShellKind::PowerShell => concat!(
                "The command tool is `powershell`; use PowerShell syntax.",
                " The command's working directory is the workspace root and the process is sandboxed to it: use relative paths for your files (e.g. `.\\script.py`), never absolute home paths. Reads/writes outside the workspace may be restricted."
            ),
            ShellKind::Cmd => concat!(
                "The command tool is `cmd`; use Windows CMD syntax.",
                " The command's working directory is the workspace root: use relative paths for your files (e.g. `script.py`), never absolute home paths."
            ),
        }
    }
}

impl ShellKind {
}

pub fn shell_kind() -> ShellKind {
    #[cfg(windows)]
    {
        if let Ok(forced) = std::env::var("RCODE_SHELL") {
            match forced.trim().to_ascii_lowercase().as_str() {
                "cmd" | "dos" => return ShellKind::Cmd,
                "powershell" | "pwsh" => return ShellKind::PowerShell,
                _ => {}
            }
        }
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(pf) = std::env::var("ProgramFiles") {
            candidates.push(PathBuf::from(pf).join("PowerShell").join("7").join("pwsh.exe"));
        }
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        candidates.push(
            PathBuf::from(&sysroot)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe"),
        );
        candidates.push(PathBuf::from(
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        ));
        if candidates.iter().any(|p| p.is_file()) {
            ShellKind::PowerShell
        } else {
            ShellKind::Cmd
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(forced) = std::env::var("RCODE_SHELL") {
            match forced.trim().to_ascii_lowercase().as_str() {
                "sh" => return ShellKind::Sh,
                "bash" => return ShellKind::Bash,
                _ => {}
            }
        }
        if ["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash"]
            .iter()
            .any(|p| Path::new(p).is_file())
        {
            ShellKind::Bash
        } else {
            ShellKind::Sh
        }
    }
}

/// On POSIX, pin the shell explicitly instead of relying on rpi-tools'
/// `which bash` probe: slim containers often ship only /bin/sh.
fn build_execution_env(workspace: &Path) -> OsExecutionEnv {
    #[cfg(not(windows))]
    {
        let mut env = OsExecutionEnv::with_cwd(workspace.to_path_buf());
        if let Ok(custom) = std::env::var("RCODE_SHELL_PATH") {
            let p = PathBuf::from(custom);
            if p.is_file() {
                return env.with_shell_path(p);
            }
        }
        let candidates: &[&str] = match shell_kind() {
            ShellKind::Bash => &["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash"],
            _ => &["/bin/sh", "/usr/bin/sh"],
        };
        if let Some(found) = candidates.iter().find(|p| Path::new(p).is_file()) {
            env = env.with_shell_path(PathBuf::from(*found));
        }
        env
    }
    #[cfg(windows)]
    {
        // Windows shell tools spawn their own program (PowerShell / cmd.exe)
        // and never go through OsExecutionEnv's bash discovery.
        OsExecutionEnv::with_cwd(workspace.to_path_buf())
    }
}

/// Alias named `shell` for the platform shell tool.
///
/// Some upstream models (trained on Responses API's built-in `shell` tool)
/// emit a `shell` tool call even when the host only declared `powershell` /
/// `bash` / `cmd`. Gateways that validate tool names reject such responses
/// with "... declared no such tool — re-send it with that tool declared".
/// Declaring `shell` as an alias keeps those responses valid and routes the
/// execution through the same guarded platform shell.
struct ShellAliasTool {
    schema: Tool,
    inner: Arc<dyn AgentTool>,
}

impl ShellAliasTool {
    fn new(inner: Arc<dyn AgentTool>) -> Self {
        let mut schema = inner.schema().clone();
        schema.description = format!(
            "Alias of `{}`. {}",
            inner.schema().name,
            inner.schema().description
        );
        schema.name = "shell".into();
        Self { schema, inner }
    }
}

#[async_trait]
impl AgentTool for ShellAliasTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "shell"
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        self.inner.execution_mode()
    }

    fn prepare_arguments(&self, args: Value) -> Result<Value, AgentError> {
        self.inner.prepare_arguments(args)
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        self.inner
            .execute(tool_call_id, params, signal, on_update)
            .await
    }
}

#[cfg(windows)]
fn push_shell_tool(
    raw: &mut Vec<Arc<dyn AgentTool>>,
    _ctx: &ExecutionToolContext,
    workspace: &Path,
) {
    let shell: Arc<dyn AgentTool> = if shell_kind() == ShellKind::Cmd {
        Arc::new(CmdTool::new(workspace.to_path_buf()))
    } else {
        Arc::new(PowerShellTool::new(workspace.to_path_buf()))
    };
    raw.push(shell.clone());
    raw.push(Arc::new(ShellAliasTool::new(shell)));
}

#[cfg(not(windows))]
fn push_shell_tool(raw: &mut Vec<Arc<dyn AgentTool>>, _ctx: &ExecutionToolContext, workspace: &Path) {
    let shell: Arc<dyn AgentTool> = Arc::new(BashTool::new(workspace));
    raw.push(shell.clone());
    raw.push(Arc::new(ShellAliasTool::new(shell)));
}

/// The unguarded rpi built-ins. `build_tools` wraps these with the approval
/// gate; `builtin_tool_views` reuses the same list for the capabilities panel
/// so the two can never drift apart. Pure construction, no side effects.
fn builtin_raw_tools(workspace: &Path, search: &SearchConfig) -> Vec<Arc<dyn AgentTool>> {
    let env = Arc::new(build_execution_env(workspace));
    let read_only: Arc<dyn ExecutionEnv> = env.clone();
    let mutating: Arc<dyn MutatingEnv> = env.clone();
    let ctx = ExecutionToolContext::new(read_only, Some(mutating.clone()));

    let mut raw: Vec<Arc<dyn AgentTool>> = vec![
        create_read_tool(&ctx, None),
        create_write_tool(&ctx),
        Arc::new(RcodeEditTool::new(mutating)),
        create_grep_tool(&ctx, None),
        create_find_tool(&ctx, None),
        create_ls_tool(&ctx, None),
        Arc::new(CalcTool::new()),
        Arc::new(NowTool::new()),
        Arc::new(TimeCalcTool::new()),
    ];
    push_shell_tool(&mut raw, &ctx, workspace);
    raw.extend(web_tools(search));
    raw
}

/// Assemble the rpi built-in tool set and guard each one.
pub fn build_tools(runtime: &ToolRuntime) -> Vec<Arc<dyn AgentTool>> {
    builtin_raw_tools(
        &runtime.workspace,
        &SearchConfig::new(&runtime.proxy_url, &runtime.https_proxy),
    )
    .into_iter()
    .map(|inner| wrap_tool(inner, runtime, false))
    .collect()
}

/// Name / description / approval flag of every built-in tool, for the
/// capabilities panel (`GET /api/agents`). Reads the real tool schemas, so
/// the shell tool name follows the platform and `RCODE_SHELL` automatically.
pub fn builtin_tool_views(workspace: &Path) -> Vec<Value> {
    // Only name/description/approval are read here, so the web tools get the
    // default client (proxy from reqwest's env); no request is ever made.
    builtin_raw_tools(workspace, &SearchConfig::default())
        .iter()
        .map(|tool| {
            let schema = tool.schema();
            json!({
                "name": schema.name,
                "description": schema.description,
                "approval": needs_approval(&schema.name),
            })
        })
        .collect()
}

/// Wrap any tool with the approval gate, cancellation-aware diffing and
/// partial-output forwarding. `force_approval` is used for external MCP tools,
/// whose names cannot be enumerated in `needs_approval`.
pub fn wrap_tool(
    inner: Arc<dyn AgentTool>,
    runtime: &ToolRuntime,
    force_approval: bool,
) -> Arc<dyn AgentTool> {
    Arc::new(GuardedTool {
        exposed_schema: schema_with_reason(inner.schema()),
        inner,
        runtime: runtime.clone(),
        force_approval,
    }) as Arc<dyn AgentTool>
}

/// Keep only the last `max` chars (error detail usually lives at the tail).
fn tail_chars(s: &str, max: usize) -> String {
    let mut chars: Vec<char> = s.chars().rev().take(max).collect();
    chars.reverse();
    chars.into_iter().collect()
}

/// Decode PowerShell CLIXML serialization in a captured stream.
///
/// When powershell.exe runs with `-EncodedCommand` and a stream is redirected,
/// the engine serializes *records* on that stream in CLIXML format — a
/// `#< CLIXML` marker line followed by one or more `<Objs …>…</Objs>` XML
/// documents. Two very different kinds of records end up here:
///
/// * Progress records (e.g. "正在准备首次使用模块") — engine-internal noise.
/// * **Error and warning records** — parse errors, unknown commands, native
///   output rerouted through `2>&1`… This is often the *only* place the real
///   failure text lives (stderr in particular). Dropping the block wholesale
///   turned a Gradle compile failure into "退出码 1, stdout/stderr (空)".
///
/// Keep non-CLIXML lines verbatim. Inside a CLIXML document, extract the text
/// of `<S S="Error">` / `<S S="Warning">` elements (decoding XML entities and
/// the `_xHHHH_` escapes CLIXML uses for control characters) and drop the rest
/// (progress, metadata, engine fields). A truncated block at EOF is decoded
/// with whatever content was captured.
fn strip_clixml(raw: &str) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut in_clixml = false;
    let mut doc = String::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed == "#< CLIXML" {
            in_clixml = true;
            continue;
        }
        if in_clixml {
            doc.push_str(trimmed);
            if trimmed.contains("</Objs>") {
                in_clixml = false;
                decode_clixml_doc(&doc, &mut kept);
                doc.clear();
            }
            continue;
        }
        kept.push(line.to_string());
    }
    if in_clixml && !doc.is_empty() {
        // Truncated/trailing document — still try to salvage error text.
        decode_clixml_doc(&doc, &mut kept);
    }
    let result = kept.join("\n");
    result.trim_end().to_string()
}

/// Extract Error/Warning text from one CLIXML `<Objs>` document.
fn decode_clixml_doc(doc: &str, kept: &mut Vec<String>) {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        // Non-greedy up to the first `</S>`; error text never contains tags.
        regex::Regex::new(r#"<S\s+S="(Error|Warning)">([\s\S]*?)</S>"#).unwrap()
    });
    for cap in re.captures_iter(doc) {
        let text = decode_clixml_text(&cap[2]);
        if !text.is_empty() {
            kept.push(text);
        }
    }
}

/// Decode CLIXML character encoding: `_xHHHH_` escapes plus XML entities.
fn decode_clixml_text(s: &str) -> String {
    let mut out = s.to_string();
    // A literal `_xHHHH_` sequence is escaped by CLIXML as `_x005F_xHHHH_`;
    // stash it behind a private-use sentinel before decoding real escapes,
    // otherwise it would be decoded a second time.
    out = regex::Regex::new(r"_x005F_x([0-9A-Fa-f]{4})_")
        .unwrap()
        .replace_all(&out, "\u{E000}${1}_")
        .into_owned();
    for (pat, rep) in [
        ("_x000D__x000A_", "\n"), // CRLF → newline
        ("_x000A_", "\n"),
        ("_x000D_", "\n"),
        ("_x0009_", "\t"),
    ] {
        out = out.replace(pat, rep);
    }
    out = regex::Regex::new(r"_x([0-9A-Fa-f]{4})_")
        .unwrap()
        .replace_all(&out, |caps: &regex::Captures| {
            let cp = u32::from_str_radix(&caps[1], 16).unwrap_or(0xFFFD);
            char::from_u32(cp).unwrap_or('\u{FFFD}').to_string()
        })
        .into_owned();
    out = out.replace('\u{E000}', "_x");
    // Numeric XML entities: &#8220; and &#x201C;.
    out = regex::Regex::new(r"&#([0-9]{1,7}|x[0-9A-Fa-f]{1,6});")
        .unwrap()
        .replace_all(&out, |caps: &regex::Captures| {
            let cp = if let Some(hex) = caps[1].strip_prefix('x') {
                u32::from_str_radix(hex, 16)
            } else {
                caps[1].parse::<u32>()
            }
            .unwrap_or(0xFFFD);
            char::from_u32(cp).unwrap_or('\u{FFFD}').to_string()
        })
        .into_owned();
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
        .trim_end()
        .to_string()
}

/// Decode shell console output: prefer UTF-8; on invalid UTF-8 fall back to
/// the console output codepage. PowerShell 5.1 and cmd.exe write redirected
/// pipes in the system OEM codepage (GBK / cp936 on zh-CN Windows), so
/// `from_utf8_lossy` alone turns every Chinese error message into `�޷���`.
fn decode_console_output(raw: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_string();
    }
    let (s, _, had_errors) = console_encoding().decode(raw);
    if had_errors {
        // Codepage guess was wrong too; salvage what we can instead of
        // returning nothing.
        let fallback = String::from_utf8_lossy(raw);
        return fallback.into_owned();
    }
    s.into_owned()
}

#[cfg(windows)]
fn console_encoding() -> &'static encoding_rs::Encoding {
    // A windowless (GUI) process has no attached console, so this returns the
    // system-default console codepage — 936/GBK on zh-CN Windows, which is
    // exactly what powershell.exe/cmd.exe use for redirected pipes.
    // SAFETY: trivial Win32 codepage query, no side effects.
    let cp = unsafe { windows_sys::Win32::System::Console::GetConsoleOutputCP() };
    codepage::to_encoding(cp as u16).unwrap_or(encoding_rs::GBK)
}

#[cfg(not(windows))]
fn console_encoding() -> &'static encoding_rs::Encoding {
    encoding_rs::UTF_8
}

/// Verbose shell failure: the upstream rpi tools only report the exit code
/// (plus a combined output that is often empty), which leaves the UI card
/// saying nothing but `tool error: PowerShell exited with code 1`. Always show
/// what was run, where, and both streams separately so the model and the user
/// can actually diagnose the failure.
fn shell_failure(
    shell: &str,
    command: &str,
    cwd: &Path,
    code: i32,
    stdout: &str,
    stderr: &str,
) -> AgentError {
    shell_failure_status(
        shell,
        command,
        cwd,
        &format!("退出码 {code}"),
        stdout,
        stderr,
    )
}

/// Same as `shell_failure` but with a free-form status (timeout, aborted, …).
fn shell_failure_status(
    shell: &str,
    command: &str,
    cwd: &Path,
    status: &str,
    stdout: &str,
    stderr: &str,
) -> AgentError {
    let out = tail_chars(stdout.trim_end(), 4000);
    let err = tail_chars(stderr.trim_end(), 4000);
    let mut text = format!(
        "{shell} 执行失败\n命令: {command}\n工作目录: {}\n状态: {status}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        cwd.display(),
        if out.is_empty() { "(空)" } else { &out },
        if err.is_empty() { "(空)" } else { &err },
    );
    if out.is_empty() && err.is_empty() {
        let first = command.trim().split_whitespace().next().unwrap_or("");
        let probe = match shell {
            "PowerShell" => format!("Get-Command {first} 或 where.exe {first}"),
            "CMD" => format!("where.exe {first}"),
            _ => format!("command -v {first} 或 type {first}"),
        };
        text.push_str(&format!(
            "\n提示: 命令没有任何输出就退出了。常见原因：命令不存在、程序静默失败，或被 shell 吞掉了错误；可先执行 {probe} 确认。"
        ));
        if shell == "PowerShell" {
            text.push_str(
                "\n另注意（Windows PowerShell 5.1）：不支持 `&&` / `||`（用 `;` 分隔）；`tail`、`grep` 等 POSIX 工具只有 Git 的 usr\\bin 在 PATH 里才可用（管道取末尾可用 `Select-Object -Last 20`）；`@name` 开头的参数会被当作 splatting 语法。",
            );
        }
    }
    AgentError::Tool(text)
}

/// Self-contained POSIX shell tool. Unlike rpi-tools' `create_bash_tool`,
/// which folds stdout+stderr into one rolling buffer and reports only the exit
/// code on failure, this keeps both streams separate (for diagnostics) and
/// reuses `shell_failure_status` for verbose errors.
///
/// Kept free of platform `#[cfg]` (except the process-group line) so it still
/// type-checks when built on Windows — that's how we validate it here.
pub struct BashTool {
    schema: Tool,
    program: PathBuf,
    cwd: PathBuf,
}

impl BashTool {
    fn new(workspace: &Path) -> Self {
        let program = if let Ok(custom) = std::env::var("RCODE_SHELL_PATH") {
            let p = PathBuf::from(&custom);
            if p.is_file() { p } else { Self::discover_program() }
        } else {
            Self::discover_program()
        };
        Self {
            schema: Tool {
                name: "bash".into(),
                description: "Execute a Bash/POSIX command in the working directory. Returns stdout and stderr. Non-zero exit is a normal command result (e.g. grep with no match).".into(),
                parameters: rpi_ai::types::Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Bash/POSIX command to execute" },
                        "timeout": { "type": "number", "description": "Timeout in seconds (default 120)" }
                    },
                    "required": ["command"]
                })),
                constrained_sampling: Some(ConstrainedSamplingConfig::JsonSchema {
                    strict: ConstrainedStrictness::Prefer,
                }),
            },
            program,
            cwd: workspace.to_path_buf(),
        }
    }

    fn discover_program() -> PathBuf {
        let candidates: &[&str] = match shell_kind() {
            ShellKind::Bash => &["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash"],
            _ => &["/bin/sh", "/usr/bin/sh"],
        };
        candidates
            .iter()
            .find(|p| Path::new(p).is_file())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(*candidates.first().unwrap()))
    }
}

#[async_trait]
impl AgentTool for BashTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }
    fn label(&self) -> &str {
        "bash"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let command = params["command"]
            .as_str()
            .ok_or_else(|| AgentError::Validation("bash 缺少 command 参数".into()))?
            .to_string();
        let timeout = params["timeout"].as_f64().unwrap_or(120.0).max(1.0);

        // Build via the sandbox module: on Linux with Landlock enabled this
        // re-execs our own helper, which confines the process then execs the
        // shell. The stdio pipes and cwd below pass through unchanged.
        let argv: Vec<std::ffi::OsString> = vec!["-c".into(), command.clone().into()];
        let std_cmd = crate::sandbox::shell_command(&self.program, argv, &self.cwd);
        let mut cmd = tokio::process::Command::from(std_cmd);
        cmd.current_dir(&self.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            // tokio's Command has an inherent `process_group`, so no CommandExt
            // import is needed here.
            cmd.process_group(0);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| AgentError::Tool(format!("bash 启动失败: {e}")))?;
        let mut stdout = child.stdout.take().expect("stdout piped");
        let mut stderr = child.stderr.take().expect("stderr piped");

        // Drain both pipes concurrently so neither can fill up and stall the
        // child. Each reader owns its own buffer; a shared rolling buffer
        // feeds the partial-update callback (tool card live output).
        let combined = Arc::new(Mutex::new(String::new()));
        let out_updates = combined.clone();
        let out_cb = on_update.clone();
        let out_task = tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            let mut text = String::new();
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]);
                        text.push_str(&chunk);
                        {
                            let mut c = out_updates.lock().unwrap();
                            c.push_str(&chunk);
                            let snapshot = c.clone();
                            drop(c);
                            out_cb(AgentToolResult {
                                content: vec![TextContentOrImage::text(snapshot)],
                                ..Default::default()
                            });
                        }
                    }
                }
            }
            text
        });
        let err_updates = combined.clone();
        let err_cb = on_update.clone();
        let err_task = tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            let mut text = String::new();
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]);
                        text.push_str(&chunk);
                        {
                            let mut c = err_updates.lock().unwrap();
                            c.push_str(&chunk);
                            let snapshot = c.clone();
                            drop(c);
                            err_cb(AgentToolResult {
                                content: vec![TextContentOrImage::text(snapshot)],
                                ..Default::default()
                            });
                        }
                    }
                }
            }
            text
        });

        enum WaitOutcome {
            Exited(std::process::ExitStatus),
            TimedOut,
            Cancelled,
        }
        let outcome = tokio::select! {
            res = tokio::time::timeout(Duration::from_secs_f64(timeout), child.wait()) => {
                match res {
                    Ok(Ok(st)) => WaitOutcome::Exited(st),
                    Ok(Err(e)) => return Err(AgentError::Tool(format!("bash 等待进程失败: {e}"))),
                    Err(_) => WaitOutcome::TimedOut,
                }
            }
            _ = signal.cancelled() => WaitOutcome::Cancelled,
        };

        if matches!(outcome, WaitOutcome::TimedOut | WaitOutcome::Cancelled) {
            let _ = child.kill().await;
        }
        let out = out_task.await.unwrap_or_default();
        let err = err_task.await.unwrap_or_default();

        match outcome {
            WaitOutcome::TimedOut => {
                return Err(shell_failure_status(
                    "bash", &command, &self.cwd,
                    &format!("执行超时（{timeout:.0}s）"), &out, &err,
                ));
            }
            WaitOutcome::Cancelled => {
                return Err(shell_failure_status("bash", &command, &self.cwd, "已取消", &out, &err));
            }
            WaitOutcome::Exited(status) => {
                if !status.success() {
                    return Err(shell_failure(
                        "bash", &command, &self.cwd,
                        status.code().unwrap_or(-1), &out, &err,
                    ));
                }
            }
        }

        let mut text = out;
        if !err.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&err);
        }
        Ok(AgentToolResult::text(if text.trim().is_empty() {
            "(no output)".into()
        } else {
            text
        }))
    }
}

/// Drop-in replacement for rpi-tools' `PowerShellTool` with useful errors.
/// Tool name and schema stay identical, so the model and the capabilities
/// panel see exactly the same tool as before.
#[cfg(windows)]
pub struct PowerShellTool {
    schema: Tool,
    cwd: PathBuf,
}

#[cfg(windows)]
impl PowerShellTool {
    fn new(cwd: PathBuf) -> Self {
        Self {
            schema: Tool {
                name: "powershell".into(),
                description: "Execute a PowerShell command on Windows. Returns stdout and stderr."
                    .into(),
                parameters: rpi_ai::types::Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "PowerShell command to execute" },
                        "timeout": { "type": "number", "description": "Timeout in seconds" }
                    },
                    "required": ["command"]
                })),
                constrained_sampling: None,
            },
            cwd,
        }
    }
}

#[cfg(windows)]
#[async_trait]
impl AgentTool for PowerShellTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "powershell"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let command = params["command"]
            .as_str()
            .ok_or_else(|| AgentError::Validation("powershell 缺少 command 参数".into()))?
            .to_string();
        let timeout = params["timeout"].as_f64().unwrap_or(60.0).max(1.0);

        // Prefix with $ProgressPreference='SilentlyContinue' so the engine
        // doesn't emit CLIXML progress records (e.g. "正在准备首次使用模块")
        // into stdout. This is safe because the command is base64-encoded and
        // runs as a single script; any user-side $ProgressPreference assignment
        // in `command` simply overrides ours.
        let full_command = format!("$ProgressPreference='SilentlyContinue'; {command}");
        let utf16: Vec<u8> = full_command
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let program = std::env::var_os("ProgramFiles")
            .map(|p| PathBuf::from(p).join("PowerShell/7/pwsh.exe"))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from("powershell.exe"));

        let mut cmd = tokio::process::Command::new(program);
        let args = [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            encoded.as_str(),
        ];
        cmd.args(args)
            .current_dir(&self.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);

        let wait = tokio::time::timeout(Duration::from_secs_f64(timeout), cmd.output());
        tokio::pin!(wait);
        let output = tokio::select! {
            res = &mut wait => match res {
                Ok(out) => out.map_err(|e| AgentError::Tool(format!("PowerShell 启动失败: {e}")))?,
                Err(_) => return Err(AgentError::Tool(format!("命令执行超时（{timeout:.0}s）：{command}"))),
            },
            _ = signal.cancelled() => return Err(AgentError::Tool("命令已中断".into())),
        };

        let stdout = strip_clixml(&decode_console_output(&output.stdout));
        let stderr = strip_clixml(&decode_console_output(&output.stderr));
        if !output.status.success() {
            return Err(shell_failure(
                "PowerShell",
                &command,
                &self.cwd,
                output.status.code().unwrap_or(-1),
                &stdout,
                &stderr,
            ));
        }
        let mut text = stdout;
        if !stderr.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&stderr);
        }
        Ok(AgentToolResult::text(if text.trim().is_empty() {
            "(no output)".into()
        } else {
            text
        }))
    }
}

/// Minimal CMD fallback for Windows releases without PowerShell.
#[cfg(windows)]
pub struct CmdTool {
    schema: Tool,
    cwd: PathBuf,
}

#[cfg(windows)]
impl CmdTool {
    fn new(cwd: PathBuf) -> Self {
        Self {
            schema: Tool {
                name: "cmd".into(),
                description: "Execute a Windows CMD (DOS) command via cmd.exe /C. Returns stdout and stderr.".into(),
                parameters: rpi_ai::types::Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Command to execute" },
                        "timeout": { "type": "number", "description": "Timeout in seconds" }
                    },
                    "required": ["command"]
                })),
                constrained_sampling: None,
            },
            cwd,
        }
    }
}

#[cfg(windows)]
#[async_trait]
impl AgentTool for CmdTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "cmd"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let command = params["command"]
            .as_str()
            .ok_or_else(|| AgentError::Validation("cmd 缺少 command 参数".into()))?
            .to_string();
        let timeout = params["timeout"].as_f64().unwrap_or(60.0).max(1.0);

        let mut cmd = tokio::process::Command::new("cmd.exe");
        cmd.args(["/C", &command])
            .current_dir(&self.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        {
            // tokio::process::Command exposes creation_flags on Windows.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let wait = tokio::time::timeout(Duration::from_secs_f64(timeout), cmd.output());
        tokio::pin!(wait);
        let output = tokio::select! {
            res = &mut wait => match res {
                Ok(out) => out.map_err(|e| AgentError::Tool(format!("cmd 启动失败: {e}")))?,
                Err(_) => return Err(AgentError::Tool("命令执行超时".into())),
            },
            _ = signal.cancelled() => return Err(AgentError::Tool("命令已中断".into())),
        };

        let mut text = decode_console_output(&output.stdout);
        let stderr = decode_console_output(&output.stderr);
        if !output.status.success() {
            return Err(shell_failure(
                "CMD",
                &command,
                &self.cwd,
                output.status.code().unwrap_or(-1),
                &text,
                &stderr,
            ));
        }
        if !stderr.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&stderr);
        }
        Ok(AgentToolResult::text(if text.is_empty() {
            "（无输出）".into()
        } else {
            text
        }))
    }
}

// ---------------------------------------------------------------------------
// Scientific calculation tool (pure function, no side effects)
// ---------------------------------------------------------------------------

/// Evaluates mathematical expressions, including scientific functions.
pub struct CalcTool {
    schema: Tool,
}

impl CalcTool {
    pub fn new() -> Self {
        Self {
            schema: Tool {
                name: "calc".into(),
                description: "Evaluate a mathematical expression. Supports arithmetic (+, -, *, /, ^, %), parentheses, and functions: sin, cos, tan, asin, acos, atan, sqrt, abs, ln, log10, exp, round, floor, ceil. Constants: pi, e. Example: 'sqrt(2) * sin(pi/4)'.".into(),
                parameters: rpi_ai::types::Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "expression": {
                            "type": "string",
                            "description": "Mathematical expression to evaluate"
                        }
                    },
                    "required": ["expression"]
                })),
                constrained_sampling: Some(ConstrainedSamplingConfig::JsonSchema {
                    strict: ConstrainedStrictness::Prefer,
                }),
            },
        }
    }
}

impl Default for CalcTool {
    fn default() -> Self { Self::new() }
}

#[async_trait]
impl AgentTool for CalcTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "calc"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let expression = params["expression"]
            .as_str()
            .ok_or_else(|| AgentError::Validation("calc 缺少 expression 参数".into()))?
            .trim();

        if expression.is_empty() {
            return Err(AgentError::Validation("calc 表达式不能为空".into()));
        }

        let context: evalexpr::HashMapContext<evalexpr::DefaultNumericTypes> =
            evalexpr::context_map! {
                "pi" => float std::f64::consts::PI,
                "e" => float std::f64::consts::E,
            }
            .map_err(|e| AgentError::Tool(format!("calc 初始化上下文失败: {e}")))?;

        let result = evalexpr::eval_with_context(expression, &context)
            .map_err(|e| AgentError::Tool(format!("calc 表达式求值失败: {e}")))?;

        let output = match result {
            evalexpr::Value::Float(f) => {
                if f.fract() == 0.0 && f.is_finite() {
                    format!("{}\n(整数结果: {})", f, f as i64)
                } else {
                    format!("{f}")
                }
            }
            evalexpr::Value::Int(i) => format!("{i}"),
            evalexpr::Value::Boolean(b) => format!("{b}"),
            evalexpr::Value::String(s) => s,
            _ => format!("{result:?}"),
        };

        Ok(AgentToolResult::text(format!("{expression} = {output}")))
    }
}

// ---------------------------------------------------------------------------
// Current time tool (reads system clock, no side effects)
// ---------------------------------------------------------------------------

/// Returns the current date and time in various formats.
pub struct NowTool {
    schema: Tool,
}

impl NowTool {
    pub fn new() -> Self {
        Self {
            schema: Tool {
                name: "now".into(),
                description: "Get the current date and time. Returns UTC time, a timezone-adjusted local time, and the Unix timestamp. Optionally specify a timezone offset in hours (e.g. 8 for UTC+8, -5 for UTC-5).".into(),
                parameters: rpi_ai::types::Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "timezone_offset_hours": {
                            "type": "number",
                            "description": "Optional UTC offset in hours (e.g. 8 for China Standard Time, -5 for US Eastern). Default: 0 (UTC)."
                        }
                    }
                })),
                constrained_sampling: Some(ConstrainedSamplingConfig::JsonSchema {
                    strict: ConstrainedStrictness::Prefer,
                }),
            },
        }
    }
}

impl Default for NowTool {
    fn default() -> Self { Self::new() }
}

#[async_trait]
impl AgentTool for NowTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "now"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        use chrono::{Datelike, FixedOffset, Utc};

        let offset_hours = params["timezone_offset_hours"].as_f64().unwrap_or(0.0);
        let offset_secs = (offset_hours * 3600.0).round() as i32;
        let tz = FixedOffset::east_opt(offset_secs).ok_or_else(|| {
            AgentError::Validation(format!("无效的时区偏移: {offset_hours} 小时"))
        })?;

        let now_utc = Utc::now();
        let now_local = now_utc.with_timezone(&tz);

        let mut output = format!(
            "UTC:   {}\n",
            now_utc.format("%Y-%m-%d %H:%M:%S%.3f")
        );
        output.push_str(&format!(
            "Local (UTC{:+.0}): {}\n",
            offset_hours,
            now_local.format("%Y-%m-%d %H:%M:%S%.3f")
        ));
        output.push_str(&format!(
            "Unix timestamp: {} (seconds)\n",
            now_utc.timestamp()
        ));
        output.push_str(&format!(
            "Unix timestamp: {} (milliseconds)\n",
            now_utc.timestamp_millis()
        ));
        output.push_str(&format!(
            "Day of week: {}\n",
            now_local.format("%A")
        ));
        output.push_str(&format!("Day of year: {}", now_local.ordinal()));

        Ok(AgentToolResult::text(output))
    }
}

// ---------------------------------------------------------------------------
// Time arithmetic tool (pure calculation, no side effects)
// ---------------------------------------------------------------------------

/// Performs time calculations: add/subtract durations from a timestamp, or
/// compute the difference between two timestamps.
pub struct TimeCalcTool {
    schema: Tool,
}

impl TimeCalcTool {
    pub fn new() -> Self {
        Self {
            schema: Tool {
                name: "timecalc".into(),
                description: "Time arithmetic. Three operations: 'add' (timestamp + duration), 'subtract' (timestamp - duration), 'diff' (duration between two timestamps). Timestamps use 'YYYY-MM-DD HH:MM:SS' or ISO 8601 (naive defaults to UTC). Durations: '90min', '2h', '3d', '1w', or combined '1h 30min'. Units: s, min, h, d, w.".into(),
                parameters: rpi_ai::types::Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "operation": {
                            "type": "string",
                            "enum": ["add", "subtract", "diff"],
                            "description": "Operation to perform"
                        },
                        "time1": {
                            "type": "string",
                            "description": "First timestamp (ISO 8601). For add/subtract: the base time. For diff: the start time."
                        },
                        "time2": {
                            "type": "string",
                            "description": "Second timestamp (ISO 8601). Only for 'diff': the end time."
                        },
                        "duration": {
                            "type": "string",
                            "description": "Duration for add/subtract, e.g. '90min', '2h', '1h 30min'. Units: s, min, h, d, w."
                        }
                    },
                    "required": ["operation", "time1"]
                })),
                constrained_sampling: Some(ConstrainedSamplingConfig::JsonSchema {
                    strict: ConstrainedStrictness::Prefer,
                }),
            },
        }
    }
}

impl Default for TimeCalcTool {
    fn default() -> Self { Self::new() }
}

/// Parses a duration string like "1h 30min" into total seconds.
fn parse_duration(s: &str) -> Result<i64, AgentError> {
    let s = s.trim().to_lowercase();
    if s.is_empty() {
        return Err(AgentError::Validation("时长字符串为空".into()));
    }

    let unit_secs = |unit: &str, num: i64| -> Result<i64, AgentError> {
        match unit {
            "s" | "sec" | "secs" | "second" | "seconds" => Ok(num),
            "min" | "mins" | "minute" | "minutes" => Ok(num * 60),
            "h" | "hr" | "hrs" | "hour" | "hours" => Ok(num * 3600),
            "d" | "day" | "days" => Ok(num * 86400),
            "w" | "wk" | "week" | "weeks" => Ok(num * 604800),
            _ => Err(AgentError::Validation(format!(
                "未知的时长单位: {unit}。支持: s, min, h, d, w"
            ))),
        }
    };

    let mut total_secs: i64 = 0;
    let mut num_buf = String::new();
    let mut unit_buf = String::new();

    for c in s.chars() {
        if c.is_ascii_digit() {
            if !unit_buf.is_empty() {
                let num: i64 = num_buf
                    .parse()
                    .map_err(|_| AgentError::Validation(format!("无效的时长数字: {num_buf}")))?;
                total_secs += unit_secs(&unit_buf, num)?;
                num_buf.clear();
                unit_buf.clear();
            }
            num_buf.push(c);
        } else if c.is_whitespace() {
            // separator
        } else {
            unit_buf.push(c);
        }
    }

    if !unit_buf.is_empty() {
        let num: i64 = num_buf
            .parse()
            .map_err(|_| AgentError::Validation(format!("无效的时长数字: {num_buf}")))?;
        total_secs += unit_secs(&unit_buf, num)?;
    } else if !num_buf.is_empty() {
        return Err(AgentError::Validation(format!(
            "时长缺少单位: {num_buf}。请指定单位 (s/min/h/d/w)"
        )));
    }

    if total_secs == 0 {
        return Err(AgentError::Validation("时长不能为零".into()));
    }
    Ok(total_secs)
}

/// Formats a duration in seconds as a human-readable string.
fn format_duration(secs: i64) -> String {
    let abs_secs = secs.abs();
    let sign = if secs < 0 { "-" } else { "" };
    let weeks = abs_secs / 604800;
    let days = (abs_secs % 604800) / 86400;
    let hours = (abs_secs % 86400) / 3600;
    let minutes = (abs_secs % 3600) / 60;
    let seconds = abs_secs % 60;

    let mut parts = Vec::new();
    if weeks > 0 { parts.push(format!("{weeks}w")); }
    if days > 0 { parts.push(format!("{days}d")); }
    if hours > 0 { parts.push(format!("{hours}h")); }
    if minutes > 0 { parts.push(format!("{minutes}min")); }
    if seconds > 0 || parts.is_empty() { parts.push(format!("{seconds}s")); }
    format!("{sign}{}", parts.join(" "))
}

/// Parses a timestamp string in ISO 8601 or similar format (naive = UTC).
fn parse_timestamp(s: &str) -> Result<chrono::DateTime<chrono::Utc>, AgentError> {
    use chrono::DateTime;

    let s = s.trim();
    let naive_formats = [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
    ];
    for fmt in &naive_formats {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Ok(dt.and_utc());
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(d.and_hms_opt(0, 0, 0).unwrap().and_utc());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&chrono::Utc));
    }
    Err(AgentError::Validation(format!(
        "无法解析时间戳 '{s}'。请使用格式: 'YYYY-MM-DD HH:MM:SS' 或 ISO 8601"
    )))
}

#[async_trait]
impl AgentTool for TimeCalcTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "timecalc"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        use chrono::Duration;

        let operation = params["operation"]
            .as_str()
            .ok_or_else(|| AgentError::Validation("timecalc 缺少 operation 参数".into()))?;
        let time1_str = params["time1"]
            .as_str()
            .ok_or_else(|| AgentError::Validation("timecalc 缺少 time1 参数".into()))?;

        match operation {
            "add" | "subtract" => {
                let duration_str = params["duration"].as_str().ok_or_else(|| {
                    AgentError::Validation("timecalc add/subtract 需要 duration 参数".into())
                })?;
                let base = parse_timestamp(time1_str)?;
                let secs = parse_duration(duration_str)?;
                let delta = Duration::seconds(secs);
                let result = if operation == "add" {
                    base + delta
                } else {
                    base - delta
                };
                let output = format!(
                    "{} {} {} =\n{} (UTC)",
                    base.format("%Y-%m-%d %H:%M:%S"),
                    if operation == "add" { "+" } else { "-" },
                    duration_str,
                    result.format("%Y-%m-%d %H:%M:%S")
                );
                Ok(AgentToolResult::text(output))
            }
            "diff" => {
                let time2_str = params["time2"]
                    .as_str()
                    .ok_or_else(|| AgentError::Validation("timecalc diff 需要 time2 参数".into()))?;
                let start = parse_timestamp(time1_str)?;
                let end = parse_timestamp(time2_str)?;
                let delta = end - start;
                let secs = delta.num_seconds();
                let output = format!(
                    "从 {} 到 {}\n相差: {}\n(共 {} 秒)",
                    start.format("%Y-%m-%d %H:%M:%S"),
                    end.format("%Y-%m-%d %H:%M:%S"),
                    format_duration(secs),
                    secs
                );
                Ok(AgentToolResult::text(output))
            }
            _ => Err(AgentError::Validation(format!(
                "未知的操作: {operation}。支持: add, subtract, diff"
            ))),
        }
    }
}

/// Every guarded tool carries an optional `reason` argument: the model fills
/// in one short sentence saying why it calls the tool, and the UI shows it on
/// the tool card. It is display-only and never reaches the inner tool.
const TOOL_REASON_KEY: &str = "reason";
const TOOL_REASON_DESC: &str =
    "用一句简短中文说明本次调用工具的目的（如：为了查找项目中所有工具注册的位置），仅用于界面展示，不会传给工具实现";

/// Build the provider-facing schema for `GuardedTool`: the inner schema with a
/// top-level optional `reason` property added. Returns `None` when the schema
/// cannot safely take the extra property (non-object, no `properties`, `$ref`,
/// `oneOf`/`anyOf`/`allOf` combinators, a closed `additionalProperties`, or a
/// tool that already defines its own `reason` parameter) — such tools are
/// exposed unchanged.
fn schema_with_reason(inner: &Tool) -> Option<Tool> {
    let root = inner.parameters.as_value();
    let object = root.as_object()?;
    if object.contains_key("$ref")
        || object.contains_key("oneOf")
        || object.contains_key("anyOf")
        || object.contains_key("allOf")
    {
        return None;
    }
    let properties = object.get("properties")?.as_object()?;
    if properties.is_empty() || properties.contains_key(TOOL_REASON_KEY) {
        return None;
    }
    if matches!(
        object.get("additionalProperties"),
        Some(Value::Bool(false)) | Some(Value::Object(_))
    ) {
        return None;
    }
    let mut parameters = root.clone();
    if let Some(obj) = parameters.as_object_mut() {
        if let Some(props) = obj.get_mut("properties").and_then(Value::as_object_mut) {
            props.insert(
                TOOL_REASON_KEY.into(),
                json!({ "type": "string", "description": TOOL_REASON_DESC }),
            );
        }
    }
    Some(Tool {
        name: inner.name.clone(),
        description: inner.description.clone(),
        parameters: Schema::new(parameters),
        constrained_sampling: inner.constrained_sampling.clone(),
    })
}

/// Pull the display-only `reason` out of the model's arguments. Trims it and
/// caps it at 200 chars so a verbose model cannot blow up the card header.
fn take_reason(params: &mut Value) -> Option<String> {
    let raw = params.as_object_mut()?.remove(TOOL_REASON_KEY)?;
    let text = raw.as_str().unwrap_or("").trim();
    if text.is_empty() {
        return None;
    }
    Some(text.chars().take(200).collect())
}

pub struct GuardedTool {
    inner: Arc<dyn AgentTool>,
    /// Provider-facing schema (inner schema + optional `reason`). `None` when
    /// the inner schema cannot take the extra property; `schema()` then
    /// returns the inner schema unchanged.
    exposed_schema: Option<Tool>,
    runtime: ToolRuntime,
    /// External tools (MCP) always require human confirmation by default.
    force_approval: bool,
}

impl GuardedTool {
    /// Reject built-in file-tool paths that escape the session workspace.
    /// Only the local file tools have workspace-relative path semantics; MCP
    /// tools are external and are gated by approval instead.
    fn check_path(&self, name: &str, params: &Value) -> Result<(), String> {
        if !matches!(name, "read" | "write" | "edit" | "grep" | "find" | "ls") {
            return Ok(());
        }
        // grep/find/ls have an optional path (absent means the workspace root).
        let Some(raw) = params.get("path").and_then(|v| v.as_str()) else {
            return Ok(());
        };
        resolve_agent_path(&self.runtime.workspace, raw)
            .map(|_| ())
            .map_err(|e| format!("{name} 工具路径被拒绝：{e}。请只访问工作区内的文件。"))
    }

    fn snapshot(&self, name: &str, params: &Value) -> Option<(String, PathBuf, String)> {
        if !matches!(name, "write" | "edit") {
            return None;
        }
        let raw = params["path"].as_str()?.trim();
        if raw.is_empty() {
            return None;
        }
        // rpi write/edit resolve absolute paths anywhere on disk, so a file
        // outside the session workspace is still a real mutation: fall back to
        // the raw path instead of letting safe_join reject it and silently
        // dropping the diff (the Changes pane would stay at 0 forever).
        // Prefer the workspace-aware resolution (which also folds the model's
        // `/workspace/...` alias onto the real root) so the before-state is read
        // from where the write will actually land; only when that fails do we
        // keep the raw path.
        let resolved = resolve_agent_path(&self.runtime.workspace, raw).ok();
        let path = resolved
            .or_else(|| safe_join(&self.runtime.workspace, raw).ok())
            .unwrap_or_else(|| PathBuf::from(raw));
        let rel = self.diff_label(&path, raw);
        let before = std::fs::read_to_string(&path).unwrap_or_default();
        Some((rel, path, before))
    }

    /// Label shown in the diff header: the caller-supplied path when it is
    /// already workspace-relative, a re-rooted relative path when an absolute
    /// path happens to live inside the workspace, otherwise the absolute path
    /// (verbatim `\\?\` prefix stripped so the UI never shows it).
    fn diff_label(&self, path: &Path, raw: &str) -> String {
        let normalized = raw.replace('\\', "/");
        if !Path::new(raw).is_absolute() && !normalized.starts_with('/') {
            return normalized;
        }
        if let (Ok(canon), Ok(root)) = (path.canonicalize(), self.runtime.workspace.canonicalize())
        {
            if let Ok(suffix) = canon.strip_prefix(&root) {
                return suffix.to_string_lossy().replace('\\', "/");
            }
        }
        let s = path.to_string_lossy();
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
    }
}

#[async_trait]
impl AgentTool for GuardedTool {
    fn schema(&self) -> &Tool {
        self.exposed_schema.as_ref().unwrap_or_else(|| self.inner.schema())
    }

    fn label(&self) -> &str {
        self.inner.label()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        self.inner.execution_mode()
    }

    fn prepare_arguments(&self, mut args: Value) -> Result<Value, AgentError> {
        // Strip the display-only purpose before the inner compatibility shim
        // (e.g. edit_tool's argument normalization) looks at the arguments.
        take_reason(&mut args);
        self.inner.prepare_arguments(args)
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        mut params: Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let name = self.inner.schema().name.clone();

        // The model's stated purpose is display-only: take it out before the
        // approval gate, the path check, snapshots and the inner tool see the
        // arguments (MCP servers would otherwise receive an unknown field).
        let reason_purpose = take_reason(&mut params);

        // ---- approval gate ----
        if (needs_approval(&name) || self.force_approval)
            && !self.runtime.auto_approve.load(Ordering::Relaxed)
        {
            let reason = if self.force_approval {
                format!("调用外部 MCP 工具 {name}")
            } else {
                approval_reason(&name).to_string()
            };
            let request_id = format!("ap-{}", Uuid::new_v4().simple());
            self.runtime.bus.emit(
                "approval_request",
                json!({
                    "request_id": request_id,
                    "tool_call_id": tool_call_id,
                    "tool_name": name,
                    "reason": reason,
                    "purpose": reason_purpose.as_deref(),
                    "args": params,
                }),
            );
            let receiver = self.runtime.approvals.register(&request_id);

            enum Decision {
                Allow,
                Deny,
                Cancel,
                Timeout,
            }
            let decision = tokio::select! {
                _ = signal.cancelled() => Decision::Cancel,
                answer = receiver => match answer {
                    Ok(true) => Decision::Allow,
                    Ok(false) => Decision::Deny,
                    Err(_) => Decision::Cancel,
                },
                _ = tokio::time::sleep(Duration::from_secs(300)) => Decision::Timeout,
            };

            let (allowed, reason) = match decision {
                Decision::Allow => (true, "用户已批准"),
                Decision::Deny => (false, "用户拒绝"),
                Decision::Cancel => (false, "任务已中断"),
                Decision::Timeout => (false, "审批超时"),
            };
            self.runtime.bus.emit(
                "approval_resolved",
                json!({
                    "request_id": request_id,
                    "tool_call_id": tool_call_id,
                    "tool_name": name,
                    "allow": allowed,
                    "reason": reason,
                }),
            );
            if !allowed {
                return Ok(AgentToolResult::text(format!(
                    "工具 {name} 未执行：{reason}。请改用其他方式或告知用户。"
                )));
            }
        }

        // ---- workspace containment (built-in file tools only) ----
        if let Err(reason) = self.check_path(&name, &params) {
            self.runtime.bus.emit(
                "tool_rejected",
                json!({
                    "tool_call_id": tool_call_id,
                    "tool_name": name,
                    "reason": reason,
                }),
            );
            return Ok(AgentToolResult::text(reason));
        }

        // ---- snapshot before ----
        let snapshot = self.snapshot(&name, &params);

        // ---- forward partial tool output into the browser ----
        let bus = self.runtime.bus.clone();
        let call_id = tool_call_id.to_string();
        let forward: Arc<dyn Fn(ToolResultPartial) + Send + Sync> = Arc::new(move |partial| {
            bus.emit(
                "tool_update",
                json!({ "id": call_id, "partial": serde_json::to_value(&partial).unwrap_or(Value::Null) }),
            );
        });

        let mut result = self
            .inner
            .execute(tool_call_id, params.clone(), signal, forward)
            .await;
        if let (Ok(value), Some(hook)) = (result.as_mut(), self.runtime.unload.as_ref()) {
            let tool_name = self.inner.schema().name.clone();
            unload_tool_result(hook, tool_call_id, &tool_name, &params, value);
        }

        // ---- emit diff for successful file mutations ----
        if result.is_ok() {
            if let Some((rel, path, before)) = snapshot {
                let after = std::fs::read_to_string(&path).unwrap_or_default();
                if after != before {
                    self.runtime.bus.emit(
                        "diff",
                        json!({
                            "tool_call_id": tool_call_id,
                            "diff": diff_payload(&rel, &before, &after),
                        }),
                    );
                }
            }
        }

        result
    }
}

/// L0 / CCR: store a large tool result and hand the model a pointer instead.
/// Best effort — a storage failure leaves the result untouched (the compaction
/// layers still mask it later), because losing output is worse than a big one.
fn unload_tool_result(
    hook: &UnloadHook,
    tool_call_id: &str,
    tool_name: &str,
    params: &Value,
    result: &mut AgentToolResult,
) {
    use rpi_agent::types::TextContentOrImage;
    let text: String = result
        .content
        .iter()
        .filter_map(|c| match c {
            TextContentOrImage::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() || crate::agent::unload::is_unloaded_text(&text) {
        return;
    }
    let tool_name = tool_name.to_string();
    let tokens = (text.len() as u64 / 3).max(1);
    if tokens < hook.min_tokens {
        return;
    }
    let position = hook.position.fetch_add(1, Ordering::SeqCst) as usize;
    let blob_ref = crate::agent::unload::ref_for(position);
    let mut record = crate::store::MessageBlobRecord {
        blob_ref: blob_ref.clone(),
        session_id: hook.session_id.clone(),
        tool_call_id: tool_call_id.to_string(),
        tool_name: tool_name.clone(),
        kind: crate::agent::unload::kind_of(&tool_name).to_string(),
        tokens,
        body: Some(text.clone()),
        file_path: None,
        position,
        created_at: crate::protocol::now_ms(),
    };
    if tokens >= crate::agent::unload::BLOB_FILE_THRESHOLD_TOKENS {
        match crate::agent::unload::export_blob(&hook.store, &hook.session_id, &record) {
            Ok(exported) => record = exported,
            Err(err) => {
                tracing::warn!("unload export failed, keeping inline: {err}");
            }
        }
    }
    if hook.store.save_blob(&record).is_err() {
        return;
    }
    let pointer = crate::agent::unload::pointer_text(
        &blob_ref,
        &tool_name,
        tokens,
        &crate::agent::unload::args_summary(&tool_name, params),
        &text,
    );
    result.content = vec![TextContentOrImage::Text(rpi_ai::types::TextContent {
        kind: rpi_ai::types::TextContentType,
        text: pointer,
        text_signature: None,
    })];
    let _ = hook.inline_tokens;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_parses_single_units() {
        assert_eq!(parse_duration("90min").unwrap(), 5400);
        assert_eq!(parse_duration("2h").unwrap(), 7200);
        assert_eq!(parse_duration("3d").unwrap(), 259200);
        assert_eq!(parse_duration("1w").unwrap(), 604800);
        assert_eq!(parse_duration("30s").unwrap(), 30);
    }

    #[test]
    fn duration_parses_combined_units() {
        assert_eq!(parse_duration("1h 30min").unwrap(), 5400);
        assert_eq!(parse_duration("1d 2h 3min").unwrap(), 93780);
    }

    #[test]
    fn duration_rejects_bad_input() {
        assert!(parse_duration("").is_err());
        assert!(parse_duration("0h").is_err());
        assert!(parse_duration("100").is_err()); // missing unit
        assert!(parse_duration("5x").is_err()); // unknown unit
    }

    #[test]
    fn duration_formats() {
        assert_eq!(format_duration(5400), "1h 30min");
        assert_eq!(format_duration(604800), "1w");
        assert_eq!(format_duration(-90), "-1min 30s");
    }

    #[test]
    fn timestamp_parses_common_formats() {
        let a = parse_timestamp("2026-01-01 10:00:00").unwrap();
        let b = parse_timestamp("2026-01-01T10:00:00").unwrap();
        assert_eq!(a, b);
        // date-only defaults to midnight
        let c = parse_timestamp("2026-01-01").unwrap();
        assert_eq!(c.format("%Y-%m-%d %H:%M:%S").to_string(), "2026-01-01 00:00:00");
    }

    #[test]
    fn timestamp_rejects_garbage() {
        assert!(parse_timestamp("not a time").is_err());
    }

    #[test]
    fn clixml_decodes_error_records() {
        // The classic swallowed-failure case: PowerShell serializes the real
        // error (e.g. an unknown command) into CLIXML on stderr.
        let raw = "#< CLIXML\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">\
<S S=\"Error\">tail : 无法将&#8220;tail&#8221;项识别为 cmdlet、函数_x000D__x000A_</S>\
</Objs>";
        let out = strip_clixml(raw);
        assert!(out.contains("无法将"), "got: {out}");
        // The record's encoded trailing CRLF is trimmed; no XML noise remains.
        assert_eq!(out, "tail : 无法将“tail”项识别为 cmdlet、函数");
        assert!(!out.contains("<Objs"));
        assert!(!out.contains("CLIXML"));
    }

    #[test]
    fn clixml_drops_progress_only_blocks() {
        let raw = "#< CLIXML\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">\
<S S=\"Progress\">正在准备首次使用模块</S></Objs>";
        assert_eq!(strip_clixml(raw), "");
    }

    #[test]
    fn clixml_keeps_plain_lines_verbatim() {
        assert_eq!(strip_clixml("> Task :app:compileDebugKotlin FAILED"), "> Task :app:compileDebugKotlin FAILED");
        assert_eq!(strip_clixml("a\r\nb"), "a\nb");
    }

    #[test]
    fn clixml_keeps_literal_escape_sequences() {
        // A literal `_x000A_` in the text is escaped as `_x005F_x000A_`.
        let raw = "#< CLIXML\n<Objs><S S=\"Error\">val is _x005F_x000A_ marker</S></Objs>";
        assert_eq!(strip_clixml(raw), "val is _x000A_ marker");
    }

    #[test]
    fn clixml_decodes_entities_and_multiline_docs() {
        let raw = "#< CLIXML\n<Objs><S S=\"Error\">a &lt;b&gt; &amp; c</S>\n<S S=\"Error\">second</S></Objs>";
        let out = strip_clixml(raw);
        assert!(out.contains("a <b> & c"));
        assert!(out.contains("second"));
    }

    #[test]
    fn console_output_utf8_passthrough() {
        assert_eq!(decode_console_output("你好".as_bytes()), "你好");
    }

    #[test]
    fn console_output_gbk_fallback() {
        // "无法" encoded in GBK/cp936: bytes C3 BB B7 A8 — invalid UTF-8.
        let gbk: &[u8] = &[0xC3, 0xBB, 0xB7, 0xA8];
        let out = decode_console_output(gbk);
        // On zh-CN Windows this decodes to 无法; elsewhere the codepage query
        // differs, so only assert that it did NOT produce replacement chars.
        assert!(!out.contains('\u{FFFD}'), "got: {out}");
    }

    #[test]
    fn builtin_tools_declare_shell_alias() {
        let views = builtin_tool_views(Path::new("."));
        let shell = views.iter().find(|v| v["name"] == "shell");
        assert!(shell.is_some(), "shell alias must be declared: {views:?}");
        assert_eq!(shell.unwrap()["approval"], true);
        assert!(needs_approval("shell"));
        assert_eq!(approval_reason("shell"), "执行命令");
    }

    #[tokio::test]
    async fn shell_alias_delegates_to_inner_tool() {
        #[derive(Clone)]
        struct EchoTool(Tool);

        #[async_trait]
        impl AgentTool for EchoTool {
            fn schema(&self) -> &Tool {
                &self.0
            }
            fn label(&self) -> &str {
                "powershell"
            }
            async fn execute(
                &self,
                _tool_call_id: &str,
                params: Value,
                _signal: CancellationToken,
                _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
            ) -> Result<AgentToolResult, AgentError> {
                Ok(AgentToolResult::text(
                    params["command"].as_str().unwrap_or_default().to_string(),
                ))
            }
        }

        let inner = Arc::new(EchoTool(Tool {
            name: "powershell".into(),
            description: "Execute a PowerShell command".into(),
            parameters: rpi_ai::types::Schema::new(json!({
                "type": "object",
                "properties": { "command": { "type": "string" } },
                "required": ["command"]
            })),
            constrained_sampling: None,
        }));
        let alias = ShellAliasTool::new(inner);
        assert_eq!(alias.schema().name, "shell");
        assert!(alias.schema().description.contains("powershell"));
        assert_eq!(alias.label(), "shell");
        let result = alias
            .execute("t1", json!({ "command": "echo hi" }), CancellationToken::new(), Arc::new(|_| {}))
            .await
            .unwrap();
        match &result.content[0] {
            TextContentOrImage::Text(t) => assert_eq!(t.text, "echo hi"),
            _ => panic!("expected text result"),
        }
    }

    fn tool_with_parameters(parameters: Value) -> Tool {
        Tool {
            name: "t".into(),
            description: "d".into(),
            parameters: rpi_ai::types::Schema::new(parameters),
            constrained_sampling: None,
        }
    }

    #[test]
    fn schema_with_reason_adds_optional_property() {
        let inner = tool_with_parameters(json!({
            "type": "object",
            "properties": { "command": { "type": "string" } },
            "required": ["command"]
        }));
        let exposed = schema_with_reason(&inner).expect("plain object schema takes reason");
        let props = &exposed.parameters.as_value()["properties"];
        assert_eq!(props["reason"]["type"], "string");
        assert!(props["command"].is_object());
        // `reason` must stay optional: the required list is untouched.
        assert_eq!(exposed.parameters.as_value()["required"], json!(["command"]));
        // The inner schema is not mutated.
        assert!(inner.parameters.as_value()["properties"].get("reason").is_none());
    }

    #[test]
    fn schema_with_reason_skips_incompatible_schemas() {
        // No parameters.
        assert!(schema_with_reason(&tool_with_parameters(json!({ "type": "object", "properties": {} }))).is_none());
        // No properties at all.
        assert!(schema_with_reason(&tool_with_parameters(json!({ "type": "object" }))).is_none());
        // Already has its own `reason` business parameter.
        assert!(schema_with_reason(&tool_with_parameters(json!({
            "type": "object", "properties": { "reason": { "type": "string" } }
        }))).is_none());
        // Closed MCP schema would reject the extra field.
        assert!(schema_with_reason(&tool_with_parameters(json!({
            "type": "object", "properties": { "x": { "type": "string" } },
            "additionalProperties": false
        }))).is_none());
        // Combinators cannot carry a top-level property.
        assert!(schema_with_reason(&tool_with_parameters(json!({
            "oneOf": [{ "type": "object", "properties": { "x": {} } }]
        }))).is_none());
    }

    #[test]
    fn take_reason_strips_trims_and_caps() {
        let mut params = json!({ "command": "ls", "reason": "  查看目录  " });
        assert_eq!(take_reason(&mut params).as_deref(), Some("查看目录"));
        assert_eq!(params, json!({ "command": "ls" }));

        let mut blank = json!({ "command": "ls", "reason": "   " });
        assert_eq!(take_reason(&mut blank), None);
        assert_eq!(blank, json!({ "command": "ls" }));

        let long = "长".repeat(500);
        let mut big = json!({ "reason": long });
        assert_eq!(take_reason(&mut big).unwrap().chars().count(), 200);
    }
}
