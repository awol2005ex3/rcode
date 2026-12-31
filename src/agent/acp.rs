//! ACP (Agent Client Protocol) 客户端：让外部 agent 通过标准协议接管本会话。
//!
//! rcode 在这里扮演 **client**（编辑器）角色，而不是 agent 角色：
//!
//! * rcode 启动外部 ACP agent 作为子进程，用 stdio 传 JSON-RPC 2.0
//!   （每行一个消息，与 `agent/mcp.rs` 的传输层同构，但方法名/字段名不同）。
//! * 外部 agent 干活期间，它把过程通过 `session/update` 通知推回来；这里把
//!   每条更新翻译成 rcode 的 `WireEvent`，用**原会话的 EventBus** 发出，
//!   于是过程照常进入 `events` 表与 SSE 时间线（不变量 1：先写库再广播）。
//! * 外部 agent 反过来向 rcode 请求能力：`session/request_permission`（授权）、
//!   `fs/read_text_file` / `fs/write_text_file`（工作区文件）。授权走 rcode
//!   已有的 `ApprovalBroker`，用户仍在原会话的界面上点批准。
//! * 外部 agent 结束后，它的结论被写进 `messages` 表，原会话的模型下一轮
//!   就能接着干——不变量 13：上下文（messages）与界面回放（events）是两套数据，
//!   这里是显式缝合点，不是把两者混在一起。
//!
//! 当前实现是**单向接管**：外部 agent 跑完一轮，把结果交回原会话，由原会话
//! 继续。协议本身支持双向，但双向需要一套会话同步状态机，不在本次范围内。
//!
//! 不引入新依赖：传输层照 `mcp.rs` 手写，只用仓库已有的 tokio / serde_json。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use rpi_agent::AgentMessage;
use rpi_ai::{Content, UserContent};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::events::{SharedApprovals, SharedBus};
use crate::mcp::Transport;
use crate::protocol::{AcpAgentConfig, McpEntry, PromptImage, now_ms};
use crate::skills::Skill;

/// ACP 协议版本（v1 稳定版）。
const PROTOCOL_VERSION: u32 = 1;

/// 等待外部 agent 响应单个 JSON-RPC 请求的上限。
const REQUEST_TIMEOUT_SECS: u64 = 120;

/// 单个 `session/update` 文本块的字节上限，防止外部 agent 灌爆事件表。
const MAX_TEXT_BYTES: usize = 64 * 1024;

/// 外部 agent 结论回灌进 `messages` 表时的字节上限。
const MAX_HANDOFF_BYTES: usize = 12_000;

/// 授权请求等待用户响应的上限（秒）。与内置审批门一致。
const PERMISSION_TIMEOUT_SECS: u64 = 300;

/// 读文件时返回给外部 agent 的最大字节数。
const MAX_READ_BYTES: usize = 512 * 1024;

/// 注入到 `session/prompt` 的 skills 目录 + AGENTS.md 上限。
const MAX_SKILLS_CONTEXT_BYTES: usize = 24 * 1024;

/// 注入到 `session/prompt` 的对话历史摘要上限。
pub const MAX_HISTORY_BYTES: usize = 32 * 1024;

/// 对话历史最多带入的条数 / 单条文本上限。
const MAX_HISTORY_MESSAGES: usize = 40;
const MAX_HISTORY_ENTRY_BYTES: usize = 1500;

/// skills 目录 + 历史 + AGENTS.md 的总上限，防止把 prompt 撑爆。
const MAX_CONTEXT_PREFIX_BYTES: usize = 96 * 1024;

/// 目录条目上限，与 `skills::prompt_section` 保持一致。
const MAX_ACP_SKILLS: usize = 80;

/// 物化单个 DB / 用户级 skill 时附带的文件数与体积上限。
const MAX_MATERIALIZED_SKILL_FILES: usize = 40;
const MAX_MATERIALIZED_SKILL_BYTES: usize = 256 * 1024;
const MAX_MATERIALIZED_SKILL_TOTAL: usize = 1024 * 1024;

/// 一条发往外部 agent 的 JSON-RPC 调用。
struct RpcCall {
    payload: String,
    /// `Some((id, sender))` 表示这是一次需要应答的请求。
    reply: Option<(i64, oneshot::Sender<Result<Value, String>>)>,
}

/// 外部 agent 主动发来的消息。
///
/// 请求不能丢：外部 agent 会一直等应答。所以单独走一条通道，由
/// `Client::prompt` 统一处理。
#[derive(Debug)]
pub enum Inbound {
    /// `session/update` 通知：外部 agent 的过程输出（无需应答）。
    Update(Value),
    /// `session/request_permission`
    Permission {
        id: Value,
        params: Value,
    },
    /// `fs/read_text_file`
    ReadTextFile { id: Value, params: Value },
    /// `fs/write_text_file`
    WriteTextFile { id: Value, params: Value },
    /// 未支持的方法：按 JSON-RPC 规范回 `-32601`。
    Unsupported { id: Value, method: String },
}

/// 外部 ACP agent 的连接。
pub struct Client {
    tx: mpsc::UnboundedSender<RpcCall>,
    next_id: AtomicI64,
    /// 外部 agent 发来的、等待 rcode 应答的调用。
    inbound_rx: Mutex<mpsc::UnboundedReceiver<Inbound>>,
    /// 保持子进程存活：task 被 abort 时子进程随之被杀。
    _task: tokio::task::JoinHandle<()>,
}

/// 外部 agent 的基本信息（`initialize` 响应里拿到的）。
#[derive(Debug, Clone)]
pub struct AgentInfo {
    pub name: String,
    pub title: Option<String>,
    pub version: String,
    /// `agentCapabilities.promptCapabilities.image`：是否接受图片内容块。
    pub supports_image: bool,
    /// `agentCapabilities.mcpCapabilities.http`：是否接受 HTTP MCP server。
    pub mcp_http: bool,
}

/// 一次接管的结果。
#[derive(Debug, Clone)]
pub struct TakeoverOutcome {
    /// `session/prompt` 返回的停止原因（end_turn / max_tokens / cancelled …）。
    pub stop_reason: String,
    /// 外部 agent 这一轮产出的正文（拼接所有 agent_message_chunk）。
    pub text: String,
    /// 回灌给原会话的交接说明。
    pub handoff: String,
}

impl Client {
    /// 启动外部 ACP agent 子进程并完成 `initialize` 握手。
    ///
    /// `env` 是附加到子进程的环境变量（如 `ANTHROPIC_MODEL` / 思考强度），
    /// 顶层环境变量仍由子进程继承。
    pub async fn start(
        command: &str,
        args: &[String],
        cwd: &Path,
        timeout: Duration,
        env: &[(String, String)],
    ) -> Result<(Arc<Self>, AgentInfo), String> {
        let command = command.trim();
        if command.is_empty() {
            return Err("ACP agent 启动命令为空".to_string());
        }
        let mut child = build_process(command, args, cwd, env)
            .spawn()
            .map_err(|e| format!("启动 ACP agent `{command}` 失败：{e}"))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "ACP agent stdin 不可用".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "ACP agent stdout 不可用".to_string())?;
        let stderr = child.stderr.take();

        let (tx, mut rx) = mpsc::unbounded_channel::<RpcCall>();
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel::<Inbound>();

        let task = tokio::spawn(async move {
            // 持有子进程：task 被 abort 时 `kill_on_drop` 会杀掉它。
            let _child = child;
            if let Some(stderr) = stderr {
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stderr).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        tracing::debug!("[acp:stderr] {line}");
                    }
                });
            }
            let mut reader = BufReader::new(stdout).lines();
            let mut pending: HashMap<i64, oneshot::Sender<Result<Value, String>>> = HashMap::new();
            loop {
                tokio::select! {
                    call = rx.recv() => {
                        let Some(call) = call else { break };
                        // ACP stdio transport is newline-delimited JSON-RPC.
                        if stdin.write_all(call.payload.as_bytes()).await.is_err()
                            || stdin.write_all(b"\n").await.is_err()
                            || stdin.flush().await.is_err()
                        {
                            break;
                        }
                        if let Some((id, sender)) = call.reply {
                            pending.insert(id, sender);
                        }
                    }
                    line = reader.next_line() => {
                        match line {
                            Ok(Some(line)) => {
                                if line.trim().is_empty() { continue; }
                                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                                    tracing::debug!("[acp] ignored non-JSON line");
                                    continue;
                                };
                                dispatch_incoming(&value, &mut pending, &inbound_tx);
                            }
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
            }
            for (_, sender) in pending {
                let _ = sender.send(Err("ACP agent 进程已退出".into()));
            }
        });

        let client = Arc::new(Self {
            tx,
            next_id: AtomicI64::new(0),
            inbound_rx: Mutex::new(inbound_rx),
            _task: task,
        });

        let info = client.initialize(timeout).await?;
        Ok((client, info))
    }

    /// `initialize` 握手：协商协议版本并声明 client 能力。
    async fn initialize(&self, timeout: Duration) -> Result<AgentInfo, String> {
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "clientCapabilities": {
                        "fs": { "readTextFile": true, "writeTextFile": true },
                        "terminal": false
                    },
                    "clientInfo": {
                        "name": "rcode",
                        "title": "rcode",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
                Some(timeout),
            )
            .await?;
        // 协议版本不匹配时明确报错，避免后续字段错位带来的怪异行为。
        let version = result
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .unwrap_or(PROTOCOL_VERSION as u64);
        if version != PROTOCOL_VERSION as u64 {
            return Err(format!(
                "ACP agent 协议版本为 {version}，rcode 只支持 {PROTOCOL_VERSION}"
            ));
        }
        let agent_info = result.get("agentInfo");
        // ACP v1: image prompt blocks are opt-in via `promptCapabilities.image`
        // (defaults to false). Only send images when the agent advertised it.
        let capabilities = result.get("agentCapabilities");
        let supports_image = capabilities
            .and_then(|v| v.get("promptCapabilities"))
            .and_then(|v| v.get("image"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mcp_capabilities = capabilities.and_then(|v| v.get("mcpCapabilities"));
        Ok(AgentInfo {
            name: agent_info
                .and_then(|v| v.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("ACP agent")
                .to_string(),
            title: agent_info
                .and_then(|v| v.get("title"))
                .and_then(Value::as_str)
                .map(str::to_string),
            version: agent_info
                .and_then(|v| v.get("version"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            supports_image,
            mcp_http: mcp_capabilities
                .and_then(|v| v.get("http"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// `session/new`：在给定工作目录开一个外部会话，并下发工作区 MCP 配置。
    ///
    /// `mode` 非空时再调用协议标准的 `session/set_mode`；不支持该方法的
    /// agent 只记警告，不中断接管。
    pub async fn new_session(
        &self,
        cwd: &Path,
        timeout: Duration,
        mode: &str,
        mcp_servers: &[Value],
    ) -> Result<String, String> {
        let result = self
            .request(
                "session/new",
                // ACP v1 requires `mcpServers` (an array, may be empty). External
                // agents using strict schema validation reject the request without it.
                json!({ "cwd": cwd.to_string_lossy(), "mcpServers": mcp_servers }),
                Some(timeout),
            )
            .await?;
        let session_id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "ACP agent 没有返回 sessionId".to_string())?;
        let mode = mode.trim();
        if !mode.is_empty() {
            if let Err(err) = self
                .request(
                    "session/set_mode",
                    json!({ "sessionId": session_id, "modeId": mode }),
                    Some(timeout),
                )
                .await
            {
                tracing::warn!("ACP session/set_mode({mode}) 失败（agent 可能不支持）：{err}");
            }
        }
        Ok(session_id)
    }

    /// `session/prompt`：发一轮用户消息（可带图片），等外部 agent 跑完这一轮。
    ///
    /// 调用方应先用 `AgentInfo::supports_image` 判断 agent 是否声明了
    /// `promptCapabilities.image`，不支持时传空 `images`。
    ///
    /// `timeout` 是**空闲超时**：每次 `session/update` 或反向请求都会重置，
    /// 因此持续有进展的长任务不会被固定的总时长掐断；真正卡住不动才报错。
    /// `on_update` 收到每条 `session/update` 的 `params`，由调用方翻译成
    /// rcode 的事件；期间外部 agent 反向发来的授权 / 文件请求由
    /// `serve_inbound` 处理并回应。
    pub async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        images: &[PromptImage],
        timeout: Duration,
        mut on_update: impl FnMut(Value),
        mut serve_inbound: impl FnMut(Inbound) -> futures_util::future::BoxFuture<'static, Value>,
    ) -> Result<TakeoverOutcome, String> {
        enum Step {
            Done(Result<Value, String>),
            Inbound(Option<Inbound>),
        }
        let params = json!({
            "sessionId": session_id,
            "prompt": build_prompt_blocks(text, images)
        });
        // inbound 与 prompt 应答并行：外部 agent 可能在跑的过程中请求授权。
        let request = self.request("session/prompt", params, None);
        tokio::pin!(request);
        let result = loop {
            let step = tokio::time::timeout(timeout, async {
                tokio::select! {
                    res = &mut request => Step::Done(res),
                    inbound = self.next_inbound() => Step::Inbound(inbound),
                }
            })
            .await
            .map_err(|_| format!("ACP 接管超时（{}s 无进展）", timeout.as_secs()))?;
            match step {
                Step::Done(res) => break res?,
                Step::Inbound(Some(inbound)) => match inbound {
                    Inbound::Update(update) => on_update(update),
                    other => {
                        let answer = serve_inbound(other).await;
                        self.reply(answer).await;
                    }
                },
                // 通道关闭：外部 agent 进程已退出，request 会自行失败。
                Step::Inbound(None) => continue,
            }
        };

        let stop_reason = result
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string();
        // v1 的 `session/prompt` 结果里可能带最终 content，作为补充文本。
        let mut text_out = String::new();
        if let Some(blocks) = result.get("content").and_then(Value::as_array) {
            for block in blocks {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    text_out.push_str(t);
                }
            }
        }
        Ok(TakeoverOutcome {
            stop_reason,
            text: text_out,
            handoff: String::new(),
        })
    }

    /// 取消当前轮次（`session/cancel` 通知）。
    pub async fn cancel(&self, session_id: &str) {
        let _ = self
            .notify("session/cancel", json!({ "sessionId": session_id }), Duration::from_secs(5))
            .await;
    }

    /// 发一个 JSON-RPC 请求并等应答。`None` 表示由调用方自己管超时。
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let payload = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .map_err(|e| e.to_string())?;
        let (sender, receiver) = oneshot::channel();
        self.tx
            .send(RpcCall {
                payload,
                reply: Some((id, sender)),
            })
            .map_err(|_| "ACP agent 进程已退出".to_string())?;
        let answer = match timeout {
            Some(duration) => tokio::time::timeout(duration, receiver)
                .await
                .map_err(|_| format!("ACP `{method}` 超时（{}s）", duration.as_secs()))?,
            None => receiver.await,
        };
        answer.map_err(|_| "ACP agent 进程已退出".to_string())?
    }

    /// 发一个 JSON-RPC 通知（无 id，不等应答）。
    async fn notify(&self, method: &str, params: Value, timeout: Duration) -> Result<(), String> {
        let payload = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))
        .map_err(|e| e.to_string())?;
        self.tx
            .send(RpcCall {
                payload,
                reply: None,
            })
            .map_err(|_| "ACP agent 进程已退出".to_string())?;
        let _ = timeout;
        Ok(())
    }

    /// 应答外部 agent 发来的请求。
    async fn reply(&self, answer: Value) {
        let payload = serde_json::to_string(&answer).unwrap_or_default();
        let _ = self.tx.send(RpcCall {
            payload,
            reply: None,
        });
    }

    /// 取下一条外部 agent 发来的调用。
    async fn next_inbound(&self) -> Option<Inbound> {
        let mut guard = self.inbound_rx.lock().await;
        guard.recv().await
    }
}

/// 把一条外部 agent 发来的 JSON-RPC 消息分派到「应答 pending」或「inbound 队列」。
fn dispatch_incoming(
    value: &Value,
    pending: &mut HashMap<i64, oneshot::Sender<Result<Value, String>>>,
    inbound_tx: &mpsc::UnboundedSender<Inbound>,
) {
    let method = value.get("method").and_then(Value::as_str);
    let id = value.get("id").cloned();
    let params = value.get("params").cloned().unwrap_or(Value::Null);

    // 通知（无 id）：只可能是 session/update。
    let Some(id) = id else {
        if method == Some("session/update") {
            let _ = inbound_tx.send(Inbound::Update(params));
        }
        return;
    };

    // 请求（带 id + method）：外部 agent 向 rcode 要能力。
    if method.is_some() {
        let inbound = match method.unwrap() {
            "session/request_permission" => Inbound::Permission { id, params },
            "fs/read_text_file" => Inbound::ReadTextFile { id, params },
            "fs/write_text_file" => Inbound::WriteTextFile { id, params },
            other => Inbound::Unsupported {
                id,
                method: other.to_string(),
            },
        };
        let _ = inbound_tx.send(inbound);
        return;
    }

    // 应答（带 id，无 method）：交给等待中的请求。
    let Some(numeric_id) = id.as_i64() else { return };
    let Some(sender) = pending.remove(&numeric_id) else {
        return;
    };
    let answer = match value.get("error") {
        Some(err) => Err(format!("ACP 错误：{err}")),
        None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
    };
    let _ = sender.send(answer);
}

/// 构造 `session/prompt` 的 `ContentBlock[]`：文本块在前，图片块用 ACP v1
/// 的 `image` 变体（`data` 为 base64，`mimeType` 为 MIME 类型）。
fn build_prompt_blocks(text: &str, images: &[PromptImage]) -> Vec<Value> {
    let mut blocks = vec![json!({ "type": "text", "text": text })];
    for image in images {
        blocks.push(json!({
            "type": "image",
            "data": image.data,
            "mimeType": image.mime_type,
        }));
    }
    blocks
}

/// 展开 `{model}` / `{effort}` 占位符。占位符对应的值为空时返回 `None`，
/// 调用方据此丢弃该参数或环境变量，而不是给 agent 传一个空值。
fn expand_placeholders(template: &str, agent: &AcpAgentConfig) -> Option<String> {
    let model = agent.model.trim();
    let effort = agent.effort.trim();
    if template.contains("{model}") && model.is_empty() {
        return None;
    }
    if template.contains("{effort}") && effort.is_empty() {
        return None;
    }
    Some(template.replace("{model}", model).replace("{effort}", effort))
}

/// 按当前 profile 的 model / 思考程度展开启动参数。
///
/// 占位符为空时丢弃该项，并顺带丢弃它前面那个「等待取值的选项 flag」
/// （如 `["--effort", "{effort}"]` → `[]`），避免给 agent 传悬空 flag。
pub fn expand_agent_args(agent: &AcpAgentConfig) -> Vec<String> {
    let mut out = Vec::with_capacity(agent.args.len());
    for arg in &agent.args {
        match expand_placeholders(arg, agent) {
            Some(value) => out.push(value),
            None => {
                if let Some(prev) = out.last() {
                    let is_flag = prev.starts_with('-')
                        && !prev.contains('=')
                        && !prev.contains("{model}")
                        && !prev.contains("{effort}");
                    if is_flag {
                        out.pop();
                    }
                }
            }
        }
    }
    out
}

/// 按当前 profile 的 model / 思考程度展开额外环境变量（`KEY=VALUE` 行）。
/// 空行与 `#` 注释行忽略；值里的 `=` 原样保留。
pub fn expand_agent_env(agent: &AcpAgentConfig) -> Vec<(String, String)> {
    agent
        .env
        .iter()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            let key = key.trim();
            if key.is_empty() {
                return None;
            }
            let value = expand_placeholders(value.trim(), agent)?;
            Some((key.to_string(), value))
        })
        .collect()
}

/// 当前 profile 的单轮超时：0 表示使用全局默认。
pub fn agent_timeout_secs(agent: &AcpAgentConfig) -> u64 {
    crate::protocol::clamp_acp_timeout_secs(agent.timeout_secs)
}

/// 把工作区 / 托管 MCP 配置转成 ACP v1 的 `session/new.mcpServers`。
///
/// 返回 `(协议配置, 脱敏摘要)`：摘要只含 name / source / transport，
/// 绝不回传 `env` / `headers`（它们常带 API key，见 `ServerConfig::view`）。
pub fn build_mcp_servers(
    workspace: &Path,
    managed: &[McpEntry],
    info: &AgentInfo,
) -> (Vec<Value>, Vec<Value>) {
    let (configs, errors) = crate::mcp::load_configs_with_managed(workspace, managed);
    for err in errors {
        tracing::warn!("[acp] MCP 配置解析：{err}");
    }
    let mut servers = Vec::new();
    let mut summary = Vec::new();
    for cfg in configs.into_values() {
        if cfg.disabled {
            continue;
        }
        let transport_kind = match cfg.transport {
            Transport::Stdio { .. } => "stdio",
            Transport::Http { .. } => "http",
        };
        let entry = match cfg.transport {
            Transport::Stdio { command, args, env } => json!({
                "name": cfg.name,
                "command": command,
                "args": args,
                // ACP v1 requires EnvVariable[] (`{name, value}`), not a JSON map.
                "env": env.into_iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect::<Vec<_>>(),
            }),
            Transport::Http { url, headers } => {
                if !info.mcp_http {
                    tracing::warn!(
                        "[acp] MCP `{}` 使用 HTTP 传输，但 agent 未声明 mcpCapabilities.http，已跳过",
                        cfg.name
                    );
                    continue;
                }
                json!({
                    "type": "http",
                    "name": cfg.name,
                    "url": url,
                    "headers": headers.into_iter()
                        .map(|(k, v)| json!({ "name": k, "value": v }))
                        .collect::<Vec<_>>(),
                })
            }
        };
        summary.push(json!({
            "name": cfg.name,
            "source": cfg.source,
            "transport": transport_kind,
        }));
        servers.push(entry);
    }
    (servers, summary)
}

/// 组装给外部 ACP agent 的 skills 目录 + AGENTS.md。
///
/// ACP v1 没有标准 skills 字段，所以把目录前置进 `session/prompt`：
/// 工作区 `.agents/skills` 与外部 agent 共享 cwd，直接给相对路径；
/// 用户目录 / DB 里的 skill 不在工作区内，物化到 `.rcode/acp/skills/`
/// 让外部 agent 能用自己的文件工具读到完整 `SKILL.md`。
pub async fn build_skills_context(workspace: &Path, managed_skills: &[Skill]) -> String {
    let skills = crate::capabilities::merge_skills(
        crate::skills::discover(workspace),
        managed_skills,
    );
    let root = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let mut out = String::from(
        "\n## 工作区 Skills\n\
         以下技能来自 rcode 的工作区配置；任务匹配时先用你的文件读取工具读取对应 `SKILL.md`，并遵照其中指示执行。\n",
    );
    for skill in skills.iter().take(MAX_ACP_SKILLS) {
        let rel = match relative_skill_path(&root, skill) {
            Some(rel) => rel,
            None => materialize_skill(workspace, skill).await.unwrap_or_else(|| {
                // 物化失败时至少把原始绝对路径告诉 agent（它的文件工具可能还能访问）。
                skill.file.to_string_lossy().replace('\\', "/")
            }),
        };
        out.push_str(&format!(
            "- `{}` [{}] {}: `{rel}`\n",
            skill.name,
            skill.source,
            one_line(&skill.description, 220)
        ));
    }
    if skills.len() > MAX_ACP_SKILLS {
        out.push_str(&format!(
            "- … 还有 {} 个技能未列出\n",
            skills.len() - MAX_ACP_SKILLS
        ));
    }
    let agents_md = crate::capabilities::read_workspace_agents_md(workspace);
    if !agents_md.is_empty() {
        out.push_str(&agents_md);
    }
    if out.len() > MAX_SKILLS_CONTEXT_BYTES {
        truncate_utf8(&mut out, MAX_SKILLS_CONTEXT_BYTES);
        out.push_str("\n…（技能目录已截断）\n");
    }
    out
}

fn relative_skill_path(root: &Path, skill: &Skill) -> Option<String> {
    let canonical = skill.file.canonicalize().ok()?;
    let rel = canonical.strip_prefix(root).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// 把工作区外的 skill（用户目录 / DB）物化到 `.rcode/acp/skills/`，
/// 返回相对工作区的 `SKILL.md` 路径。
async fn materialize_skill(workspace: &Path, skill: &Skill) -> Option<String> {
    let slug: String = skill
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    if slug.is_empty() {
        return None;
    }
    let hash = fnv1a(&skill.file.to_string_lossy());
    let rel_dir = PathBuf::from(".rcode")
        .join("acp")
        .join("skills")
        .join(format!("{slug}-{hash:08x}"));
    let dir = workspace.join(&rel_dir);
    tokio::fs::create_dir_all(&dir).await.ok()?;
    tokio::fs::write(dir.join("SKILL.md"), skill.body.as_bytes())
        .await
        .ok()?;
    // 只有目录型 skill 有附带文件；裸 `<name>.md` 的 `skill.dir` 是整个 skills
    // 根目录，整目录复制会把别的技能也拷进来。
    if skill.file.file_name().and_then(|n| n.to_str()) == Some("SKILL.md")
        && skill.file.parent() == Some(skill.dir.as_path())
    {
        let mut total = 0usize;
        for rel in crate::skills::bundled_files(&skill.dir)
            .into_iter()
            .take(MAX_MATERIALIZED_SKILL_FILES)
        {
            if rel == "SKILL.md" {
                continue;
            }
            let Ok(src) = crate::workspace::safe_join(&skill.dir, &rel) else {
                continue;
            };
            let Ok(bytes) = tokio::fs::read(&src).await else {
                continue;
            };
            if bytes.len() > MAX_MATERIALIZED_SKILL_BYTES
                || total + bytes.len() > MAX_MATERIALIZED_SKILL_TOTAL
            {
                continue;
            }
            let Ok(dst) = crate::workspace::safe_join(&dir, &rel) else {
                continue;
            };
            if let Some(parent) = dst.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            if tokio::fs::write(&dst, &bytes).await.is_ok() {
                total += bytes.len();
            }
        }
    }
    Some(rel_dir.join("SKILL.md").to_string_lossy().replace('\\', "/"))
}

fn fnv1a(s: &str) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in s.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn one_line(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(max_chars).collect();
    if flat.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// 把原会话 `messages` 压成一段可读的历史摘要，前置到 `session/prompt`。
///
/// 只读 `messages`（不变量 13：`events` 只是回放），跳过工具结果与思考块，
/// 从最近一条往前取，直到条数或字节上限；当前任务本身由 `skip_trailing_user`
/// 排除，避免重复。
pub fn build_history_context(
    messages: &[AgentMessage],
    max_bytes: usize,
    skip_trailing_user: &str,
) -> String {
    let skip = skip_trailing_user.trim();
    let mut entries: Vec<(String, String)> = Vec::new();
    for message in messages.iter().rev() {
        let (role, text) = match message {
            AgentMessage::User(user) => {
                let text = match &user.content {
                    UserContent::Text(text) => text.clone(),
                    UserContent::Blocks(blocks) => Content::text_only(blocks, "\n"),
                };
                ("用户", text)
            }
            AgentMessage::Assistant(assistant) => {
                let text = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        Content::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                ("助手", text)
            }
            // 工具结果 / thinking / 自定义消息体积大且噪声高，不带进外部 agent。
            _ => continue,
        };
        let mut text = text.trim().to_string();
        if text.is_empty() || text.starts_with("以下是与本次任务相关的历史记忆") {
            continue;
        }
        if entries.is_empty() && role == "用户" && text == skip {
            continue;
        }
        if text.len() > MAX_HISTORY_ENTRY_BYTES {
            truncate_utf8(&mut text, MAX_HISTORY_ENTRY_BYTES);
            text.push('…');
        }
        entries.push((role.to_string(), text));
        if entries.len() >= MAX_HISTORY_MESSAGES {
            break;
        }
    }
    if entries.is_empty() {
        return String::new();
    }
    // 从最新一条往前装，保证超限时丢掉的是更早的历史，而不是最近的。
    let header = "\n## 会话历史（原会话最近若干条对话，供参考）\n";
    let mut used = header.len();
    let mut kept: Vec<String> = Vec::new();
    let mut dropped = 0usize;
    // `entries` 是从最新往最早收集的，直接按此顺序装入预算即可优先保留最近消息。
    for (role, text) in entries {
        let line = format!("[{role}]: {text}\n");
        if used + line.len() > max_bytes {
            dropped += 1;
            continue;
        }
        used += line.len();
        kept.push(line);
    }
    kept.reverse();
    let mut out = String::from(header);
    for line in kept {
        out.push_str(&line);
    }
    if dropped > 0 {
        out.push_str("…（更早的历史已省略）\n");
    }
    out
}

/// 拼接 skills 目录 / AGENTS.md / 历史摘要与当前任务，并保证前缀长度有上限。
pub fn build_prompt_text(skills_context: &str, history_context: &str, task: &str) -> String {
    let mut prefix = String::with_capacity(skills_context.len() + history_context.len());
    prefix.push_str(skills_context);
    prefix.push_str(history_context);
    if prefix.len() > MAX_CONTEXT_PREFIX_BYTES {
        truncate_utf8(&mut prefix, MAX_CONTEXT_PREFIX_BYTES);
        prefix.push_str("\n…（上下文已截断）\n");
    }
    format!("{prefix}\n{task}")
}

/// 启动外部 agent 进程。Windows 上的 `.cmd` / `.bat` shim（npm/npx/uvx）必须
/// 经 `cmd.exe /C`，CreateProcess 不能直接执行它们——与 `agent/mcp.rs` 同理。
fn build_process(
    command: &str,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
) -> tokio::process::Command {
    #[cfg(windows)]
    let mut cmd = {
        let lower = command.to_ascii_lowercase();
        if lower.ends_with(".exe") || lower.ends_with(".cmd") || lower.ends_with(".bat") {
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(args);
            cmd
        } else {
            let mut cmd = tokio::process::Command::new("cmd.exe");
            cmd.arg("/C").arg(command).args(args);
            cmd
        }
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args);
        cmd
    };
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in env {
        cmd.env(key, value);
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 外部 agent 向 rcode 请求授权时，由原会话的审批门处理。
///
/// 复用 rcode 已有的 `ApprovalBroker`：事件照旧是 `approval_request`，
/// 用户在原会话界面点批准，结果通过 oneshot 回来。
pub async fn handle_permission(
    params: &Value,
    approvals: &SharedApprovals,
    bus: &SharedBus,
) -> Value {
    let tool_call = params.get("toolCall").cloned().unwrap_or(Value::Null);
    let tool_name = tool_call
        .get("title")
        .and_then(Value::as_str)
        .or_else(|| tool_call.get("kind").and_then(Value::as_str))
        .unwrap_or("ACP 工具")
        .to_string();
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // 找一个「允许」选项与一个「拒绝」选项：允许时回它的 optionId，
    // 拒绝时回拒绝项的 optionId（都没有就回 cancelled）。
    let allow_id = options
        .iter()
        .find(|o| {
            o.get("kind")
                .and_then(Value::as_str)
                .map(|k| k.starts_with("allow"))
                .unwrap_or(false)
        })
        .and_then(|o| o.get("optionId"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let reject_id = options
        .iter()
        .find(|o| {
            o.get("kind")
                .and_then(Value::as_str)
                .map(|k| k.starts_with("reject"))
                .unwrap_or(false)
        })
        .and_then(|o| o.get("optionId"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let request_id = format!("acp-{}", uuid::Uuid::new_v4().simple());
    bus.emit(
        "approval_request",
        json!({
            "request_id": request_id,
            "tool_call_id": tool_call.get("toolCallId").and_then(Value::as_str).unwrap_or(""),
            "tool_name": tool_name,
            "reason": "外部 ACP agent 请求执行敏感操作",
            "purpose": "ACP agent 请求授权",
            "args": tool_call.get("rawInput").cloned().unwrap_or(Value::Null),
        }),
    );
    let receiver = approvals.register(&request_id);

    let allowed = match tokio::time::timeout(
        Duration::from_secs(PERMISSION_TIMEOUT_SECS),
        receiver,
    )
    .await
    {
        Ok(Ok(allow)) => allow,
        Ok(Err(_)) => false,
        Err(_) => false,
    };

    bus.emit(
        "approval_resolved",
        json!({
            "request_id": request_id,
            "allowed": allowed,
            "text": if allowed { "已批准" } else { "已拒绝" },
        }),
    );

    if allowed {
        match allow_id {
            Some(option_id) => json!({
                "outcome": { "outcome": "selected", "optionId": option_id }
            }),
            None => json!({ "outcome": { "outcome": "cancelled" } }),
        }
    } else {
        match reject_id {
            Some(option_id) => json!({
                "outcome": { "outcome": "selected", "optionId": option_id }
            }),
            None => json!({ "outcome": { "outcome": "cancelled" } }),
        }
    }
}

/// 把外部 agent 给的路径解析成工作区内的真实路径。
///
/// ACP 规范要求所有路径是绝对路径，而 rcode 的 `safe_join` 只接受工作区
/// 相对路径（不变量 12：拒绝绝对路径与 `..`）。这里做一次转换：绝对路径
/// 必须落在工作区内，否则拒绝——外部 agent 不能越界访问工作区之外的文件。
fn resolve_workspace_path(workspace: &Path, path: &str) -> Result<PathBuf, String> {
    let candidate = Path::new(path.trim());
    if candidate.is_absolute() {
        let canonical_root = workspace
            .canonicalize()
            .map_err(|e| format!("无法解析工作区路径：{e}"))?;
        // 目标文件可能还不存在（写入场景），所以按父目录做边界检查。
        let normalized = normalize_path(candidate);
        let root = normalize_path(&canonical_root);
        if !normalized.starts_with(&root) {
            return Err(format!("路径超出工作区范围：{path}"));
        }
        let rel = normalized
            .strip_prefix(&root)
            .map_err(|_| format!("路径超出工作区范围：{path}"))?
            .to_string_lossy()
            .to_string();
        return crate::workspace::safe_join(workspace, &rel)
            .map_err(|e| format!("路径非法：{e}"));
    }
    crate::workspace::safe_join(workspace, path).map_err(|e| format!("路径非法：{e}"))
}

/// 规范化路径（解析 `.` 与 `..`，不解���符号链接）。
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 外部 agent 读工作区文件。路径必须落在工作区内（不变量 12）。
pub async fn handle_read_text_file(params: &Value, workspace: &Path) -> Value {
    let Some(path) = params.get("path").and_then(Value::as_str) else {
        return json!({ "error": { "code": -32602, "message": "fs/read_text_file 缺少 path" } });
    };
    let joined = match resolve_workspace_path(workspace, path) {
        Ok(p) => p,
        Err(err) => {
            return json!({ "error": { "code": -32602, "message": err } });
        }
    };
    let Ok(bytes) = tokio::fs::read(&joined).await else {
        return json!({
            "error": { "code": -32602, "message": format!("无法读取 {}", path) }
        });
    };
    let truncated = bytes.len() > MAX_READ_BYTES;
    let slice = if truncated {
        &bytes[..MAX_READ_BYTES]
    } else {
        &bytes[..]
    };
    let content = String::from_utf8_lossy(slice).to_string();
    json!({ "content": content })
}

/// 外部 agent 写工作区文件。路径必须落在工作区内（不变量 12）。
pub async fn handle_write_text_file(params: &Value, workspace: &Path) -> Value {
    let Some(path) = params.get("path").and_then(Value::as_str) else {
        return json!({ "error": { "code": -32602, "message": "fs/write_text_file 缺少 path" } });
    };
    let content = params
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let joined = match resolve_workspace_path(workspace, path) {
        Ok(p) => p,
        Err(err) => {
            return json!({ "error": { "code": -32602, "message": err } });
        }
    };
    if let Some(parent) = joined.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Err(err) = tokio::fs::write(&joined, content.as_bytes()).await {
        return json!({
            "error": { "code": -32602, "message": format!("写入失败：{err}") }
        });
    }
    json!({})
}

/// 把一条 `session/update` 翻译成 rcode 的事件。
///
/// 事件类型一律带 `acp_` 前缀，与内置 agent 的事件区分开；前端据此把
/// 外部 agent 的过程渲染成独立的一段轨迹。
pub fn translate_update(bus: &SharedBus, update: &Value) {
    let kind = update.get("sessionUpdate").and_then(Value::as_str);
    let content = update.get("content").cloned().unwrap_or(Value::Null);

    match kind {
        Some("agent_message_chunk") => {
            if let Some(text) = content_text(&content) {
                bus.emit(
                    "acp_message",
                    json!({ "text": text, "ts": now_ms() }),
                );
            }
        }
        Some("agent_thought_chunk") => {
            if let Some(text) = content_text(&content) {
                bus.emit(
                    "acp_thought",
                    json!({ "text": text, "ts": now_ms() }),
                );
            }
        }
        Some("tool_call") | Some("tool_call_update") => {
            let tool_call_id = update.get("toolCallId").and_then(Value::as_str).unwrap_or("");
            // `tool_call_update` often omits title on later updates; only send
            // `name` when present so the UI keeps the first known title.
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| update.get("name").and_then(Value::as_str));
            let status = update.get("status").and_then(Value::as_str).unwrap_or("pending");
            let mut payload = serde_json::Map::new();
            payload.insert("id".into(), json!(tool_call_id));
            if let Some(name) = title {
                payload.insert("name".into(), json!(name));
            }
            if let Some(args) = update.get("rawInput") {
                payload.insert("args".into(), args.clone());
            }
            // 第一次见到这个工具调用 → tool_start；之后 → tool_update。
            if status == "pending" {
                if let Some(kind) = update.get("kind") {
                    payload.insert("kind".into(), kind.clone());
                }
                bus.emit("acp_tool_start", Value::Object(payload));
            } else {
                payload.insert("status".into(), json!(status));
                let output = tool_output_text(&content);
                if !output.is_empty() {
                    payload.insert("text".into(), json!(output));
                }
                bus.emit("acp_tool_update", Value::Object(payload));
            }
        }
        Some("usage_update") => {
            bus.emit("acp_usage", json!({
                "used": update.get("used"),
                "size": update.get("size"),
                "cost": update.get("cost"),
            }));
        }
        Some("plan") => {
            let entries = update
                .get("entries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            bus.emit("acp_plan", json!({ "entries": entries }));
        }
        Some("current_mode_update") => {
            let mode = update
                .get("currentModeId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            bus.emit("acp_mode", json!({ "mode": mode }));
        }
        _ => {
            // 其余变体（available_commands / usage / notice / compaction …）
            // 在 rcode 的界面里没有对应呈现，静默忽略即可。
        }
    }
}

/// 从 `tool_call_update.content` 里取工具输出纯文本。
/// ACP agent 可能发数组或单个 block，文本可能嵌在 `content.content.text`
/// （如 OpenCode），也可能直接是 `content.text`。
fn tool_output_text(content: &Value) -> String {
    fn push_block(out: &mut String, block: &Value) {
        for candidate in [block, block.get("content").unwrap_or(&Value::Null)] {
            if let Some(text) = candidate.get("text").and_then(Value::as_str) {
                out.push_str(text);
                return;
            }
        }
    }
    let mut out = String::new();
    match content {
        Value::Array(blocks) => {
            for block in blocks {
                push_block(&mut out, block);
            }
        }
        Value::Object(_) => push_block(&mut out, content),
        _ => {}
    }
    out
}

/// 从一个 content block 数组或单个 block 里取纯文本。
fn content_text(content: &Value) -> Option<String> {
    let mut out = String::new();
    let mut push = |block: &Value| {
        if let Some(text) = block.get("text").and_then(Value::as_str) {
            out.push_str(text);
        }
    };
    match content {
        Value::Array(blocks) => {
            for block in blocks {
                push(block);
            }
        }
        Value::Object(_) => push(content),
        _ => {}
    }
    if out.trim().is_empty() {
        return None;
    }
    if out.len() > MAX_TEXT_BYTES {
        truncate_utf8(&mut out, MAX_TEXT_BYTES);
        out.push_str("…（已截断）");
    }
    Some(out)
}

/// 按 UTF-8 字符边界把字符串截断到不超过 `max_bytes` 字节。
/// `String::truncate` 要求参数是字符边界，直接传字节上限会在中文等
/// 多字节字符中间 panic。
pub(crate) fn truncate_utf8(s: &mut String, max_bytes: usize) {
    if s.len() > max_bytes {
        let cut = s.floor_char_boundary(max_bytes);
        s.truncate(cut);
    }
}

/// 拼出回灌给原会话模型的交接说明。
pub fn build_handoff(agent: &AgentInfo, outcome: &TakeoverOutcome) -> String {
    let mut handoff = String::new();
    handoff.push_str(&format!(
        "外部 ACP agent（{}）已接管并完成了你交代的任务。\n",
        agent.title.clone().unwrap_or_else(|| agent.name.clone())
    ));
    handoff.push_str(&format!("停止原因：{}\n", outcome.stop_reason));
    if !outcome.text.trim().is_empty() {
        handoff.push_str("\n它的结论：\n");
        handoff.push_str(outcome.text.trim());
        handoff.push('\n');
    }
    handoff.push_str("\n请基于以上结果继续原任务；外部 agent 已经完成的部分不要重复做。");
    if handoff.len() > MAX_HANDOFF_BYTES {
        truncate_utf8(&mut handoff, MAX_HANDOFF_BYTES);
        handoff.push_str("\n…（交接说明已截断）");
    }
    handoff
}

/// 外部 agent 的工作目录：始终是会话自己的工作区（不变量 18）。
pub fn session_workspace(session_workspace: &Path) -> PathBuf {
    session_workspace.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_expand_and_empty_values_drop_entries() {
        let mut agent = AcpAgentConfig {
            command: "claude-code-acp".into(),
            args: vec!["--model".into(), "{model}".into(), "--effort".into(), "{effort}".into()],
            model: "claude-sonnet-4-5".into(),
            effort: "high".into(),
            env: vec![
                "ANTHROPIC_MODEL={model}".into(),
                "CLAUDE_CODE_EFFORT_LEVEL={effort}".into(),
                "# comment".into(),
                "TOKEN=a=b".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            expand_agent_args(&agent),
            vec!["--model", "claude-sonnet-4-5", "--effort", "high"]
        );
        assert_eq!(
            expand_agent_env(&agent),
            vec![
                ("ANTHROPIC_MODEL".into(), "claude-sonnet-4-5".into()),
                ("CLAUDE_CODE_EFFORT_LEVEL".into(), "high".into()),
                ("TOKEN".into(), "a=b".into()),
            ]
        );
        // OpenCode nests the text block under `content.content.text`.
        let nested = json!([{ "type": "content", "content": { "type": "text", "text": "line 1\n" } }]);
        assert_eq!(tool_output_text(&nested), "line 1\n");
        let plain = json!({ "type": "text", "text": "hello" });
        assert_eq!(tool_output_text(&plain), "hello");
        let plain_array = json!([{ "text": "a" }, { "text": "b" }]);
        assert_eq!(tool_output_text(&plain_array), "ab");

        // No effort selected: drop the effort flag and env var, keep the rest.
        agent.effort.clear();
        assert_eq!(expand_agent_args(&agent), vec!["--model", "claude-sonnet-4-5"]);
        assert_eq!(
            expand_agent_env(&agent),
            vec![
                ("ANTHROPIC_MODEL".into(), "claude-sonnet-4-5".into()),
                ("TOKEN".into(), "a=b".into()),
            ]
        );
    }

    #[test]
    fn utf8_truncation_never_panics_on_multibyte_text() {
        let agent = AgentInfo {
            name: "acp".into(),
            title: Some("测试代理".into()),
            version: "1.0".into(),
            supports_image: false,
            mcp_http: false,
        };
        let outcome = TakeoverOutcome {
            stop_reason: "end_turn".into(),
            text: "中文结论".repeat(MAX_HANDOFF_BYTES),
            handoff: String::new(),
        };
        let handoff = build_handoff(&agent, &outcome);
        assert!(handoff.ends_with("\n…（交接说明已截断）"));
        assert!(handoff.len() <= MAX_HANDOFF_BYTES + "\n…（交接说明已截断）".len());

        let block = json!({ "type": "text", "text": "中文输出".repeat(MAX_TEXT_BYTES) });
        let text = content_text(&block).expect("non-empty text");
        assert!(text.ends_with("…（已截断）"));
        assert!(!text.contains('\u{FFFD}'));

        let mut s = "a中b文".to_string();
        truncate_utf8(&mut s, 2);
        assert_eq!(s, "a");
        let mut s = "a中b文".to_string();
        truncate_utf8(&mut s, 4);
        assert_eq!(s, "a中");
        let mut s = "a中b文".to_string();
        truncate_utf8(&mut s, 5);
        assert_eq!(s, "a中b");
        truncate_utf8(&mut s, 100);
        assert_eq!(s, "a中b");
    }

    #[test]
    fn prompt_blocks_include_acp_image_variant() {
        let images = vec![PromptImage {
            data: "iVBORw0KGgo=".into(),
            mime_type: "image/png".into(),
        }];
        assert_eq!(
            build_prompt_blocks("看这张图", &images),
            vec![
                json!({ "type": "text", "text": "看这张图" }),
                json!({ "type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png" }),
            ]
        );
        assert_eq!(
            build_prompt_blocks("只看文字", &[]),
            vec![json!({ "type": "text", "text": "只看文字" })]
        );
    }

    fn temp_workspace() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rcode-acp-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join(".agents")).expect("create temp workspace");
        dir
    }

    fn test_agent_info(mcp_http: bool) -> AgentInfo {
        AgentInfo {
            name: "acp".into(),
            title: None,
            version: "1.0".into(),
            supports_image: false,
            mcp_http,
        }
    }

    #[test]
    fn mcp_servers_convert_acp_shape_and_gate_http() {
        let ws = temp_workspace();
        std::fs::write(
            ws.join(".agents").join("mcp.json"),
            json!({ "mcpServers": {
                "local": {
                    "command": "mcp-server",
                    "args": ["--stdio"],
                    "env": { "TOKEN": "secret-value" }
                },
                "remote": {
                    "url": "https://example.invalid/mcp",
                    "headers": { "Authorization": "Bearer secret" }
                },
                "off": { "command": "should-not-appear", "disabled": true }
            }})
            .to_string(),
        )
        .expect("write mcp.json");

        let by_name = |list: &[Value], name: &str| {
            list.iter()
                .find(|v| v.get("name").and_then(Value::as_str) == Some(name))
                .cloned()
        };
        let (servers, summary) = build_mcp_servers(&ws, &[], &test_agent_info(false));
        assert!(by_name(&servers, "off").is_none());
        assert!(by_name(&servers, "remote").is_none());
        let local = by_name(&servers, "local").expect("local server");
        assert_eq!(
            local["env"],
            json!([{ "name": "TOKEN", "value": "secret-value" }])
        );
        assert!(local.get("type").is_none()); // stdio is untagged in ACP v1
        assert_eq!(by_name(&summary, "local").unwrap()["source"], "workspace");
        assert!(!json!(summary).to_string().contains("secret"));

        let (servers, _) = build_mcp_servers(&ws, &[], &test_agent_info(true));
        let remote = by_name(&servers, "remote").expect("http server when capability advertised");
        assert_eq!(remote["type"], "http");
        assert_eq!(
            remote["headers"],
            json!([{ "name": "Authorization", "value": "Bearer secret" }])
        );

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn history_context_skips_current_task_and_bounds_bytes() {
        let user = |text: &str| {
            AgentMessage::User(rpi_ai::UserMessage::new(
                UserContent::Text(text.into()),
                0,
            ))
        };
        let assistant = |text: &str| {
            let mut msg = rpi_ai::AssistantMessage::empty(
                rpi_ai::Api::OpenaiCompletions,
                "test",
                "test",
                0,
            );
            msg.content = vec![Content::text(text)];
            AgentMessage::Assistant(Box::new(msg))
        };
        let messages = vec![
            user("旧需求"),
            assistant("旧回复"),
            user("当前任务"),
        ];
        let ctx = build_history_context(&messages, MAX_HISTORY_BYTES, "当前任务");
        assert!(ctx.contains("[用户]: 旧需求"));
        assert!(ctx.contains("[助手]: 旧回复"));
        assert!(!ctx.contains("当前任务"));

        let clipped = build_history_context(
            &[user("最早的旧消息"), user("最近的新消息")],
            100,
            "当前任务",
        );
        assert!(clipped.contains("最近的新消息"));
        assert!(!clipped.contains("最早的旧消息"));
        assert!(clipped.contains("更早的历史已省略"));

        let huge = vec![user(&"中文长文本".repeat(2000))];
        let ctx = build_history_context(&huge, 512, "当前任务");
        assert!(ctx.len() <= 512 + "…（更早的历史已省略）\n".len());
        assert!(!ctx.contains('\u{FFFD}'));
    }

    #[tokio::test]
    async fn skills_context_materializes_db_skill_outside_workspace() {
        let ws = temp_workspace();
        let outside = ws.parent().unwrap().join(format!("rcode-skill-src-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&outside).expect("create skill source");
        std::fs::write(outside.join("SKILL.md"), "---\nname: db-skill\ndescription: 来自数据库\n---\n正文\n")
            .expect("write SKILL.md");
        let skill = Skill {
            name: "db-skill".into(),
            description: "来自数据库".into(),
            body: "正文\n".into(),
            dir: outside.clone(),
            file: outside.join("SKILL.md"),
            source: "ws-db",
        };
        let ctx = build_skills_context(&ws, &[skill]).await;
        assert!(ctx.contains("db-skill"));
        assert!(ctx.contains(".rcode/acp/skills/db-skill-"));
        let materialized = crate::workspace::safe_join(&ws, ".rcode/acp/skills").expect("safe join");
        let found = std::fs::read_dir(materialized)
            .expect("read materialized dir")
            .flatten()
            .any(|entry| {
                std::fs::read_to_string(entry.path().join("SKILL.md")).ok().as_deref() == Some("正文\n")
            });
        assert!(found, "db skill body should be materialized into workspace");

        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
