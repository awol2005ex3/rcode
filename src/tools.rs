//! Wraps every rpi built-in tool with:
//!   * a human approval gate (Web UI resolves it),
//!   * cancellation awareness (`Agent::abort()` / pending approvals rejected),
//!   * before/after file snapshots that produce diff events,
//!   * partial-result forwarding into the event stream.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolExecutionMode, ToolResultPartial};
use rpi_ai::Tool;
use rpi_tools::{
    ExecutionEnv, ExecutionToolContext, MutatingEnv, OsExecutionEnv, create_edit_tool,
    create_find_tool, create_grep_tool, create_ls_tool, create_read_tool, create_write_tool,
};
#[cfg(not(windows))]
use rpi_tools::create_bash_tool;
#[cfg(windows)]
use rpi_tools::create_powershell_tool;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::events::{SharedApprovals, SharedBus};
use crate::workspace::{diff_payload, safe_join};

#[derive(Clone)]
pub struct ToolRuntime {
    pub bus: SharedBus,
    pub approvals: SharedApprovals,
    pub workspace: PathBuf,
    pub auto_approve: Arc<AtomicBool>,
}

fn needs_approval(name: &str) -> bool {
    matches!(name, "bash" | "powershell" | "cmd" | "write" | "edit")
}

fn approval_reason(name: &str) -> &'static str {
    match name {
        "bash" | "powershell" | "cmd" => "执行命令",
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
        match self {
            ShellKind::Bash => "The command tool is `bash`; use POSIX shell syntax.",
            ShellKind::Sh => "The command tool is named `bash` but runs /bin/sh; use POSIX sh syntax only, no bash-specific features.",
            ShellKind::PowerShell => "The command tool is `powershell`; use PowerShell syntax.",
            ShellKind::Cmd => "The command tool is `cmd`; use Windows CMD syntax.",
        }
    }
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

#[cfg(windows)]
fn push_shell_tool(raw: &mut Vec<Arc<dyn AgentTool>>, ctx: &ExecutionToolContext, workspace: &Path) {
    if shell_kind() == ShellKind::Cmd {
        raw.push(Arc::new(CmdTool::new(workspace.to_path_buf())));
    } else {
        raw.push(create_powershell_tool(ctx));
    }
}

#[cfg(not(windows))]
fn push_shell_tool(raw: &mut Vec<Arc<dyn AgentTool>>, ctx: &ExecutionToolContext, _workspace: &Path) {
    raw.push(create_bash_tool(ctx, None));
}

/// The unguarded rpi built-ins. `build_tools` wraps these with the approval
/// gate; `builtin_tool_views` reuses the same list for the capabilities panel
/// so the two can never drift apart. Pure construction, no side effects.
fn builtin_raw_tools(workspace: &Path) -> Vec<Arc<dyn AgentTool>> {
    let env = Arc::new(build_execution_env(workspace));
    let read_only: Arc<dyn ExecutionEnv> = env.clone();
    let mutating: Arc<dyn MutatingEnv> = env.clone();
    let ctx = ExecutionToolContext::new(read_only, Some(mutating));

    let mut raw: Vec<Arc<dyn AgentTool>> = vec![
        create_read_tool(&ctx, None),
        create_write_tool(&ctx),
        create_edit_tool(&ctx),
        create_grep_tool(&ctx, None),
        create_find_tool(&ctx, None),
        create_ls_tool(&ctx, None),
    ];
    push_shell_tool(&mut raw, &ctx, workspace);
    raw
}

/// Assemble the rpi built-in tool set and guard each one.
pub fn build_tools(runtime: &ToolRuntime) -> Vec<Arc<dyn AgentTool>> {
    builtin_raw_tools(&runtime.workspace)
        .into_iter()
        .map(|inner| wrap_tool(inner, runtime, false))
        .collect()
}

/// Name / description / approval flag of every built-in tool, for the
/// capabilities panel (`GET /api/agents`). Reads the real tool schemas, so
/// the shell tool name follows the platform and `RCODE_SHELL` automatically.
pub fn builtin_tool_views(workspace: &Path) -> Vec<Value> {
    builtin_raw_tools(workspace)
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
        inner,
        runtime: runtime.clone(),
        force_approval,
    }) as Arc<dyn AgentTool>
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

        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if !stderr.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&stderr);
        }
        if !output.status.success() {
            return Err(AgentError::Tool(format!(
                "命令退出码 {}：{}",
                output.status.code().unwrap_or(-1),
                text
            )));
        }
        Ok(AgentToolResult::text(if text.is_empty() {
            "（无输出）".into()
        } else {
            text
        }))
    }
}

pub struct GuardedTool {
    inner: Arc<dyn AgentTool>,
    runtime: ToolRuntime,
    /// External tools (MCP) always require human confirmation by default.
    force_approval: bool,
}

impl GuardedTool {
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
        let path = safe_join(&self.runtime.workspace, raw).unwrap_or_else(|_| PathBuf::from(raw));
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
        self.inner.schema()
    }

    fn label(&self) -> &str {
        self.inner.label()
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
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let name = self.inner.schema().name.clone();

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

        let result = self
            .inner
            .execute(tool_call_id, params.clone(), signal, forward)
            .await;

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
