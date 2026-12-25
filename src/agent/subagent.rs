//! 子 agent 委派：定义发现 + 同步委派运行器。
//!
//! 参考实现是 `deepseek-harness/packages/subagent`（Node）。这里保留了它的
//! 「委派 seam + 类型目录 + 深度上限」三件套，但刻意做了三处取舍：
//!
//!   * **同步委派**：参考实现里委派工具立刻返回 `started subagent <name>`，
//!     子任务结束后由宿主另起一轮把结果送回父 agent。rcode 的会话是
//!     「一次 prompt = 一轮 run」的模型，父轮次结束即 idle，再唤醒父 agent
//!     需要额外的注入通道与幂等保护。因此这里让工具**等子 agent 跑完**，
//!     结论作为工具结果回到同一轮。`rpi-agent` 的工具批次本身是并发执行的
//!     （`FuturesUnordered`），父 agent 在一条消息里发起多个子 agent 依然并行。
//!   * **独立子会话**：子 agent 落在工作区库里，是一条真实会话，可在会话
//!     列表 / 时间线回放；父会话只收到 `subagent_started` / `subagent_finished`
//!     两个摘要事件。
//!   * **审批回流父会话**：子 agent 与父 agent 共享 `ApprovalBroker`，审批
//!     事件转发到父会话，用户在父会话里就能批准子 agent 的写文件 / 执行命令。
//!
//! 子 agent 的类型来自 `.agents/subagents/*.md`（frontmatter：`name` /
//! `description` / `model` / `tools`，正文即系统提示词），与 `.agents/skills`
//! 一样是**数据驱动**的能力，不是插件代码。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use rpi_agent::{
    AgentBuilder, AgentError, AgentEvent, AgentMessage, AgentTool, AgentToolResult,
    ToolResultPartial,
};
use rpi_ai::providers::faux::{FauxProvider, FauxScript};
use rpi_ai::types::Content;
use rpi_ai::{Model, Provider, Tool, UserContent, UserMessage, types::Schema};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agent::session::{RetryPolicy, build_openai_provider, make_stream_fn, map_agent_event};
use crate::agent::skills::split_frontmatter;
use crate::events::{EventBus, SharedApprovals, SharedBus, ToolTimings};
use crate::protocol::{AppConfig, BASELINE_SYSTEM_PROMPT, SessionMeta, now_ms};
use crate::store::{GlobalDb, WorkspaceDb};
use crate::tools::{ToolRuntime, build_tools, shell_kind};

/// 内置的通用研究子 agent。`.agents/subagents/*.md` 可以覆盖同名定义。
pub const BUILTIN_RESEARCHER: &str = "researcher";

/// 单个定义文件的大小上限，避免一个巨大的 md 把系统提示词撑爆。
const MAX_DEF_BYTES: u64 = 128 * 1024;

/// 父 agent 收到的子 agent 结论长度上限（超出部分中间截断）。
const MAX_RESULT_CHARS: usize = 12_000;

/// 进程内同时运行的子 agent 上限（硬顶）。配置里的并发上限只会更小。
const HARD_CONCURRENCY_CEILING: usize = 16;

/// 一个子 agent 的静态定义。
#[derive(Debug, Clone)]
pub struct SubagentDef {
    /// 唯一名称，模型用它来选择类型。
    pub name: String,
    /// 一句话说明这个子 agent 擅长什么（进父 agent 的系统提示词）。
    pub description: String,
    /// 子 agent 的系统提示词（定义文件正文）。
    pub system_prompt: String,
    /// 可选：覆盖模型。匹配 `models` 表的 `id` 或 `model_id`。
    pub model: Option<String>,
    /// 可选：工具白名单。`None` = 继承父 agent 的全量内置工具。
    pub tools: Option<Vec<String>>,
}

impl SubagentDef {
    pub fn view(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "model": self.model,
            "tools": self.tools,
        })
    }
}

/// 内置的通用研究员：没有额外角色设定，专注把一个子任务查清楚。
pub fn builtin_def() -> SubagentDef {
    SubagentDef {
        name: BUILTIN_RESEARCHER.to_string(),
        description: "通用研究子 agent：独立上下文里查代码、读文件、验证假设，最后给出结论".to_string(),
        system_prompt: String::new(),
        model: None,
        tools: None,
    }
}

/// 定义目录的搜索根：OS 用户目录在前，工作区在后（工作区覆盖同名定义）。
fn roots(workspace: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = dirs::home_dir() {
        out.push(home.join(".agents"));
    }
    out.push(workspace.join(".agents"));
    out
}

/// 发现全部可用的子 agent 类型：内置类型 + `.agents/subagents/*.md`。
pub fn discover(workspace: &Path) -> Vec<SubagentDef> {
    let mut found: BTreeMap<String, SubagentDef> = BTreeMap::new();
    found.insert(BUILTIN_RESEARCHER.to_string(), builtin_def());
    for root in roots(workspace) {
        let dir = root.join("subagents");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Some(def) = parse_def(&path) else {
                continue;
            };
            found.insert(def.name.clone(), def);
        }
    }
    found.into_values().collect()
}

/// 解析一个 `.agents/subagents/<name>.md` 定义。
fn parse_def(path: &Path) -> Option<SubagentDef> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_DEF_BYTES {
        return None;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        tracing::warn!("subagent definition unreadable, skipped: {}", path.display());
        return None;
    };
    let (frontmatter, body) = split_frontmatter(&text);
    let fallback = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = frontmatter
        .get("name")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(&fallback)
        .to_string();
    if name.is_empty() {
        return None;
    }
    let description = frontmatter
        .get("description")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| first_line(&body));
    let model = frontmatter
        .get("model")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let tools = frontmatter.get("tools").map(|raw| {
        raw.split(|c: char| c == ',' || c == '，' || c == ' ')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
    });
    Some(SubagentDef {
        name,
        description,
        system_prompt: body.trim().to_string(),
        model,
        tools,
    })
}

fn first_line(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

/// 追加到父 agent 系统提示词的「子 agent 目录」。只放名称 + 说明，
/// 完整定义留在磁盘上，模型要用时才通过 `subagent` 工具展开。
pub fn prompt_section(defs: &[SubagentDef]) -> String {
    if defs.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n## Subagents\n\
         You can delegate an independent sub-task to a sub agent with the `subagent` tool.\n\
         A sub agent starts with a fresh context: it sees only the task you write, not this\n\
         conversation. Give it everything it needs (paths, symbols, what to verify) and ask for\n\
         a conclusion, not a transcript. Independent delegations can be issued together in one\n\
         message and run in parallel.\n",
    );
    for def in defs {
        out.push_str(&format!(
            "- `{}`: {}\n",
            def.name,
            if def.description.is_empty() {
                "（无说明）"
            } else {
                &def.description
            }
        ));
    }
    out
}

/// 父 agent 交给子 agent 运行所需的一切。子 agent 不持有 `Arc<Session>`，
/// 避免 `Session → Agent → Tool → Session` 的引用环。
pub struct SubagentHost {
    /// 发起委派的会话 id（子会话的父锚点）。
    pub parent_session_id: String,
    /// 父会话所属工作区（子会话落在同一个工作区库里）。
    pub workspace_id: String,
    pub workspace: PathBuf,
    pub store: Arc<WorkspaceDb>,
    pub global: Arc<GlobalDb>,
    /// 与父 agent 共享：子 agent 的审批请求由用户在父会话里批准。
    pub approvals: SharedApprovals,
    pub timings: Arc<ToolTimings>,
    /// 摘要事件发到这里（父会话）。
    pub parent_bus: SharedBus,
    pub cfg: AppConfig,
    pub auto_approve: Arc<AtomicBool>,
    /// Parent's process-wide model call throttle (shared with every session).
    pub limiter: Arc<crate::agent::ratelimit::RateLimiter>,
    /// 当前深度：父会话为 0，子 agent 为 1。
    pub depth: u32,
}

impl SubagentHost {
    /// 当前 agent 还能不能再派一层。
    fn may_delegate(&self) -> bool {
        self.depth + 1 <= self.cfg.subagent_max_depth
    }

    /// Throttle of the child's (possibly overridden) model profile.
    fn limits(&self, cfg: &crate::protocol::AppConfig) -> crate::protocol::ModelRateLimit {
        crate::agent::ratelimit::limits_for(
            &cfg.base_url,
            &cfg.model_id,
            &cfg.api_key,
            cfg.min_interval_ms,
            cfg.rpm_per_min,
        )
    }

    /// 跑一个子 agent：建独立会话 → 跑一轮 → 落库 → 回结论。
    async fn run_child(
        &self,
        def: &SubagentDef,
        task: &str,
        context: Option<&str>,
        signal: CancellationToken,
    ) -> Result<ChildOutcome> {
        let started = Instant::now();

        // 1. 子 agent 的配置：默认继承父 agent，定义里可以覆盖模型。
        let mut cfg = self.cfg.clone();
        if let Some(want) = def.model.as_deref().filter(|s| !s.trim().is_empty()) {
            let models = self.global.models()?;
            let Some(m) = models.iter().find(|m| m.id == want || m.model_id == want) else {
                return Err(anyhow!("子 agent 指定的模型不存在：{want}"));
            };
            cfg.provider = m.provider.clone();
            cfg.model_id = m.model_id.clone();
            cfg.base_url = m.base_url.clone();
            cfg.api_key = m.api_key.clone();
            cfg.supports_vision = m.supports_vision;
            cfg.reasoning = m.reasoning;
            // The throttle belongs to the model profile, not to the parent.
            cfg.min_interval_ms = m.min_interval_ms;
            cfg.rpm_per_min = m.rpm_per_min;
        }

        // 2. 子会话：一条真实会话，可回放、可导出。
        let meta = SessionMeta {
            id: format!("s-{}", Uuid::new_v4().simple()),
            title: format!("[子] {}", title_of(task)),
            created_at: now_ms(),
            provider: cfg.provider.clone(),
            model: if cfg.provider == "faux" {
                "faux-script".into()
            } else {
                cfg.model_id.clone()
            },
            workspace_id: self.workspace_id.clone(),
            workspace: self.workspace.to_string_lossy().to_string(),
        };
        self.store.save_meta(&meta)?;
        // 归属：子会话属于父会话的 owner，登录开启时普通用户才看得到它。
        if let Some(owner) = self.global.session_owner(&self.parent_session_id)? {
            self.global.claim_session(&meta.id, &owner)?;
        }

        // 3. 子会话自己的事件总线（事件落在子会话里，可独立回放）。
        let child_bus: SharedBus = Arc::new(EventBus::open(self.store.clone(), &meta.id));
        // 审批事件转发到父会话：用户在父会话里就能批准子 agent 的敏感操作。
        let forwarder = spawn_approval_forwarder(child_bus.clone(), self.parent_bus.clone());

        let unload = if self.cfg.ccr_enabled
            && crate::agent::nudge::mode_is_tiered(&self.cfg)
        {
            Some(crate::tools::UnloadHook {
                store: self.store.clone(),
                session_id: meta.id.clone(),
                min_tokens: self.cfg.ccr_min_tool_tokens,
                inline_tokens: self.cfg.ccr_inline_tokens,
                position: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            })
        } else {
            None
        };
        let runtime = ToolRuntime {
            bus: child_bus.clone(),
            approvals: self.approvals.clone(),
            workspace: self.workspace.clone(),
            auto_approve: self.auto_approve.clone(),
            unload,
            proxy_url: self.cfg.proxy_url.clone(),
            https_proxy: self.cfg.https_proxy.clone(),
        };
        let mut tools = build_tools(&runtime);
        if let Some(allow) = def.tools.as_ref() {
            let allow: Vec<String> = allow
                .iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            tools.retain(|t| allow.contains(&t.schema().name.to_lowercase()));
        }

        // 4. 子 agent 的系统提示词：定义正文 + 基线 + 平台提示 + 角色契约。
        let brief = format!(
            "你是子 agent `{}`，由父 agent 委派了一个独立子任务。\n\
             你看不到父 agent 的对话历史，只知道下面这个任务。\n\
             完成后直接给出结论：先结论，再给支撑细节（文件路径、行号、命令输出）。\n\
             不要反问父 agent，也不要等待补充信息——缺信息时按最合理的假设继续，并在结论里说明假设。",
            def.name
        );
        let composed = format!(
            "{}\n\n{}\n{}\n\n{}",
            if def.system_prompt.is_empty() {
                "你是一个专注完成单个子任务的子 agent。"
            } else {
                &def.system_prompt
            },
            BASELINE_SYSTEM_PROMPT,
            shell_kind().hint(),
            brief
        );

        let (provider, model): (Arc<dyn Provider>, Model) = if cfg.provider == "faux" {
            let script = FauxScript::new();
            script.set_responses(crate::faux::demo_steps(task));
            let provider: Arc<dyn Provider> = FauxProvider::new(script);
            let model = provider.models()[0].clone();
            (provider, model)
        } else {
            build_openai_provider(&cfg)?
        };

        // 5. 建 Agent。子 agent 拿不到 `subagent` 工具（除非深度上限允许再派一层）。
        let child_host = Arc::new(SubagentHost {
            parent_session_id: meta.id.clone(),
            workspace_id: self.workspace_id.clone(),
            workspace: self.workspace.clone(),
            store: self.store.clone(),
            global: self.global.clone(),
            approvals: self.approvals.clone(),
            timings: self.timings.clone(),
            parent_bus: child_bus.clone(),
            cfg: cfg.clone(),
            auto_approve: self.auto_approve.clone(),
            limiter: self.limiter.clone(),
            depth: self.depth + 1,
        });
        if child_host.may_delegate() {
            tools.push(Arc::new(SubagentTool::new(child_host)));
        }

        let agent = AgentBuilder::new()
            .model(model)
            .system_prompt(composed)
            .tools(tools)
            .stream_fn(make_stream_fn(
                provider,
                Duration::from_secs(cfg.stream_idle_timeout_secs),
                RetryPolicy {
                    max_attempts: cfg.retry_max_attempts,
                    interval: Duration::from_secs(cfg.retry_interval_secs),
                    connect_timeout_secs: cfg.connect_timeout_secs,
                    limiter: Some(self.limiter.clone()),
                    limits: self.limits(&cfg),
                },
                child_bus.clone(),
                Arc::new(AtomicU64::new(0)),
            ))
            .session_id(meta.id.clone())
            .build()
            .map_err(|e| anyhow!("build subagent failed: {e:?}"))?;

        // 6. 跑一轮。订阅必须早于 prompt，否则会漏事件。
        let prompt_text = match context {
            Some(ctx) => format!("{task}\n\n补充上下文：\n{ctx}"),
            None => task.to_string(),
        };
        child_bus.emit(
            "user_message",
            json!({
                "text": prompt_text,
                "provider": cfg.provider,
                "model": if cfg.provider == "faux" { "faux-script" } else { &cfg.model_id },
            }),
        );
        let mut rx = agent.subscribe();
        let runner = agent.clone();
        let mut handle = Box::pin(tokio::spawn(async move {
            runner
                .prompt_messages(vec![AgentMessage::User(UserMessage::new(
                    UserContent::Text(prompt_text),
                    now_ms(),
                ))])
                .await
        }));
        let mut prompt_finished = false;
        let mut tool_calls = 0usize;
        let mut failure: Option<String> = None;
        let mut timed_out = false;
        let mut cancelled = false;
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.cfg.subagent_timeout_secs.max(30));

        loop {
            tokio::select! {
                _ = signal.cancelled() => {
                    cancelled = true;
                    agent.abort();
                    break;
                }
                received = rx.recv() => {
                    match received {
                        Ok(ev) => {
                            let terminal = ev.is_terminal();
                            if matches!(&ev, AgentEvent::ToolExecutionStart { .. }) {
                                tool_calls += 1;
                            }
                            map_agent_event(&child_bus, &self.timings, ev, false);
                            if terminal {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!("subagent {meta_id} event buffer overflow, skipped {skipped}", meta_id = meta.id);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    agent.abort();
                    break;
                }
                joined = &mut handle, if !prompt_finished => {
                    prompt_finished = true;
                    match joined {
                        Ok(Err(err)) => failure = Some(format!("{err:?}")),
                        Err(err) => failure = Some(format!("agent task failed: {err}")),
                        Ok(Ok(())) => {}
                    }
                    if rx.is_empty() {
                        break;
                    }
                }
            }
        }
        if !prompt_finished {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        forwarder.abort();

        // 7. 落库：子会话的 transcript 与事件流都能回放。
        let messages = agent.state().messages;
        let _ = self.store.save_messages(&meta.id, &messages);

        let text = last_assistant_text(&messages);
        let reason = if cancelled {
            "任务被中断"
        } else if timed_out {
            "运行超时"
        } else if let Some(err) = &failure {
            err.as_str()
        } else {
            "完成"
        };
        Ok(ChildOutcome {
            ok: !cancelled && !timed_out && failure.is_none(),
            text,
            session_id: meta.id.clone(),
            title: meta.title.clone(),
            duration_ms: started.elapsed().as_millis() as u64,
            tool_calls,
            reason: reason.to_string(),
        })
    }
}

/// 子 agent 跑完之后的结论。
pub struct ChildOutcome {
    pub ok: bool,
    /// 子 agent 最后一条助手消息的正文。
    pub text: String,
    pub session_id: String,
    pub title: String,
    pub duration_ms: u64,
    pub tool_calls: usize,
    /// 完成 / 超时 / 中断 / 错误摘要。
    pub reason: String,
}

/// 转发子会话的审批事件到父会话。子 agent 与父 agent 共享 `ApprovalBroker`，
/// 所以父会话里点「允许执行」就能放行子 agent 的敏感操作。
fn spawn_approval_forwarder(child_bus: SharedBus, parent_bus: SharedBus) -> tokio::task::JoinHandle<()> {
    let mut rx = child_bus.tx.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    if ev.kind == "approval_request" || ev.kind == "approval_resolved" {
                        parent_bus.emit(ev.kind.clone(), ev.payload.clone());
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

/// 进程内正在运行的子 agent 计数（跨会话共享）。
static ACTIVE_CHILDREN: AtomicUsize = AtomicUsize::new(0);

/// 并发闸门：达到上限时直接拒绝这次委派（模型会收到明确提示）。
struct ActiveChild;

impl ActiveChild {
    fn acquire(limit: usize) -> Option<Self> {
        let limit = limit.clamp(1, HARD_CONCURRENCY_CEILING);
        let current = ACTIVE_CHILDREN.fetch_add(1, Ordering::SeqCst);
        if current >= limit {
            ACTIVE_CHILDREN.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self)
    }
}

impl Drop for ActiveChild {
    fn drop(&mut self) {
        ACTIVE_CHILDREN.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 委派工具：父 agent 把一个独立子任务交给子 agent。
pub struct SubagentTool {
    schema: Tool,
    host: Arc<SubagentHost>,
}

impl SubagentTool {
    pub fn new(host: Arc<SubagentHost>) -> Self {
        Self {
            schema: Tool {
                name: "subagent".into(),
                description: "Delegate an independent sub-task to a sub agent and WAIT for its result. \
                              The sub agent starts with a fresh context (it cannot see this conversation), \
                              so write the task as if briefing someone from scratch: the goal, the \
                              relevant paths/symbols, and what a useful answer looks like. \
                              It works in the same workspace and may use the same tools; sensitive \
                              operations still need the user's approval in this session. \
                              Ask for a conclusion, not a transcript. Several independent delegations \
                              can be issued in one message and run in parallel."
                    .into(),
                parameters: Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "type": {
                            "type": "string",
                            "description": "Sub agent type from the catalogue in the system prompt. Omit for the default general researcher."
                        },
                        "task": {
                            "type": "string",
                            "description": "The sub-task for the sub agent: what to do, where to look, what to report back."
                        },
                        "context": {
                            "type": "string",
                            "description": "Optional extra context the sub agent cannot infer (parent conversation facts, constraints, expected output format)."
                        }
                    },
                    "required": ["task"]
                })),
                constrained_sampling: None,
            },
            host,
        }
    }
}

#[async_trait]
impl AgentTool for SubagentTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "subagent"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> std::result::Result<AgentToolResult, AgentError> {
        let task = params
            .get("task")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if task.is_empty() {
            return Ok(AgentToolResult::text(
                "subagent 需要 task 字段：写清楚要委派给子 agent 的任务。",
            ));
        }
        let kind = params
            .get("type")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| BUILTIN_RESEARCHER.to_string());
        let context = params
            .get("context")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let defs = discover(&self.host.workspace);
        let Some(def) = defs.iter().find(|d| d.name == kind) else {
            let names: Vec<String> = defs.iter().map(|d| d.name.clone()).collect();
            return Ok(AgentToolResult::text(format!(
                "未知的子 agent 类型「{kind}」。可用类型：{}。",
                names.join("、")
            )));
        };

        if !self.host.may_delegate() {
            return Ok(AgentToolResult::text(format!(
                "委派深度已达上限（{}），请自己完成剩余工作。",
                self.host.cfg.subagent_max_depth
            )));
        }

        let limit = self.host.cfg.subagent_max_concurrency;
        let Some(_permit) = ActiveChild::acquire(limit) else {
            return Ok(AgentToolResult::text(format!(
                "已有 {limit} 个子 agent 在运行，请先等它们结束再委派新的任务。"
            )));
        };

        let run_id = format!("sub-{}", Uuid::new_v4().simple());
        self.host
            .parent_bus
            .emit(
                "subagent_started",
                json!({
                    "run_id": run_id,
                    "name": def.name,
                    "description": def.description,
                    "task": task,
                    "parent_session_id": self.host.parent_session_id,
                    "depth": self.host.depth + 1,
                }),
            );

        let outcome = match self
            .host
            .run_child(def, &task, context.as_deref(), signal)
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!("subagent {kind} failed: {err:#}");
                self.host.parent_bus.emit(
                    "subagent_finished",
                    json!({
                        "run_id": run_id,
                        "name": def.name,
                        "ok": false,
                        "reason": format!("启动失败：{err}"),
                        "parent_session_id": self.host.parent_session_id,
                    }),
                );
                // 永远不要抛错：模型需要看到原因并自行调整，而不是触发重试风暴。
                return Ok(AgentToolResult::text(format!(
                    "子 agent 启动失败：{err}"
                )));
            }
        };

        let summary = clip_middle(&outcome.text, MAX_RESULT_CHARS);
        self.host.parent_bus.emit(
            "subagent_finished",
            json!({
                "run_id": run_id,
                "name": def.name,
                "ok": outcome.ok,
                "reason": outcome.reason,
                "session_id": outcome.session_id,
                "title": outcome.title,
                "duration_ms": outcome.duration_ms,
                "tool_calls": outcome.tool_calls,
                "summary": first_line(&summary),
                "parent_session_id": self.host.parent_session_id,
            }),
        );

        let body = if summary.trim().is_empty() {
            "（子 agent 没有给出文字结论）".to_string()
        } else {
            summary
        };
        Ok(AgentToolResult::text(format!(
            "子 agent `{}`（{}）{}，用时 {} 秒，调用工具 {} 次。\n\n结论：\n{}",
            def.name,
            outcome.reason,
            if outcome.ok { "" } else { "（未正常结束）" },
            outcome.duration_ms / 1000,
            outcome.tool_calls,
            body
        )))
    }
}

/// 最后一条有正文的助手消息。
fn last_assistant_text(messages: &[AgentMessage]) -> String {
    messages
        .iter()
        .rev()
        .find_map(|m| match m {
            AgentMessage::Assistant(a) => {
                let text = Content::text_only(&a.content, "\n");
                if text.trim().is_empty() {
                    None
                } else {
                    Some(text)
                }
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// 会话标题用的短摘要。
fn title_of(task: &str) -> String {
    let flat = task.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= 40 {
        flat
    } else {
        format!("{}…", flat.chars().take(40).collect::<String>())
    }
}

/// 中间截断：头尾保留，中间用省略号代替。
fn clip_middle(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head = max * 2 / 3;
    let tail = max - head;
    let head_text: String = text.chars().take(head).collect();
    let tail_text: String = text
        .chars()
        .skip(text.chars().count() - tail)
        .collect::<Vec<_>>()
        .into_iter()
        .collect();
    format!("{head_text}\n\n…（中间省略 {} 字）…\n\n{tail_text}", max / 3)
}

/// 能力面板里的工具条目。
pub fn tool_views() -> Vec<Value> {
    vec![json!({
        "name": "subagent",
        "description": "Delegate an independent sub-task to a sub agent and wait for its conclusion.",
        "approval": false,
    })]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_definition_frontmatter() {
        let dir = std::env::temp_dir().join(format!("rcode-subagent-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("reviewer.md");
        std::fs::write(
            &file,
            "---\nname: reviewer\ndescription: 审查员\nmodel: gpt-4o\ntools: read, grep\n---\n正文提示词\n",
        )
        .unwrap();
        let def = parse_def(&file).expect("definition should parse");
        assert_eq!(def.name, "reviewer");
        assert_eq!(def.description, "审查员");
        assert_eq!(def.model.as_deref(), Some("gpt-4o"));
        assert_eq!(
            def.tools.as_deref(),
            Some(["read".to_string(), "grep".to_string()].as_slice())
        );
        assert_eq!(def.system_prompt, "正文提示词");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_definition_is_skipped() {
        assert!(parse_def(Path::new("does-not-exist.md")).is_none());
    }

    #[test]
    fn clips_long_result_in_the_middle() {
        let text = format!("{}中{}尾{}", "头".repeat(50), "中".repeat(50), "尾".repeat(50));
        let clipped = clip_middle(&text, 60);
        assert!(clipped.starts_with('头'));
        assert!(clipped.ends_with('尾'));
        assert!(clipped.contains("中间省略"));
        assert_eq!(clip_middle("短", 60), "短");
    }

    #[test]
    fn title_stays_short() {
        assert_eq!(title_of("  检查   Cargo.toml "), "检查 Cargo.toml");
        assert!(title_of(&"长".repeat(100)).chars().count() <= 41);
    }
}