//! MCP (Model Context Protocol) client for `.agents/mcp.json`.
//!
//! Two discovery roots are merged (`~/.agents/mcp.json` and
//! `<workspace>/.agents/mcp.json`), with the workspace winning on name
//! collisions. Each enabled server is connected at Agent build time; its
//! `tools/list` result becomes one `AgentTool` per MCP tool, named
//! `mcp_<server>_<tool>`. Tools are injected through `AgentBuilder` like any
//! other tool — no plugin registry, no runtime extension point.
//!
//! Supported transports:
//!   * stdio — `command` / `args` / `env`, newline-delimited JSON-RPC on the
//!     child's stdin/stdout; the child lives as long as the Agent that owns it;
//!   * Streamable HTTP — `url` / `headers`, POST JSON-RPC with an optional
//!     `Mcp-Session-Id` round-tripped from `initialize`. If the server forgets
//!     that session (404/410, typically after it restarted) the call is
//!     re-initialized once and retried, so a cached Agent recovers without a
//!     manual reload.
//! Legacy HTTP+SSE (`"type": "sse"`, two endpoints) is intentionally not
//! supported: it needs a separate long-lived GET channel.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use rpi_ai::Tool;
use rpi_ai::types::Schema;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::skills::roots;

const PROTOCOL_VERSION: &str = "2025-03-26";
const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(120);
const HTTP_TIMEOUT: Duration = Duration::from_secs(180);

/// `initialize` params shared by the stdio path and the HTTP re-handshake.
fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": { "name": "rcode", "version": env!("CARGO_PKG_VERSION") },
    })
}

// ---------------------------------------------------------------------------
// configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub name: String,
    /// "user" or "workspace".
    pub source: &'static str,
    pub disabled: bool,
    pub transport: Transport,
}

impl ServerConfig {
    fn kind(&self) -> &'static str {
        match self.transport {
            Transport::Stdio { .. } => "stdio",
            Transport::Http { .. } => "http",
        }
    }

    /// Never expose `env` / `headers`: they routinely carry API tokens.
    pub fn view(&self) -> Value {
        json!({
            "name": self.name,
            "source": self.source,
            "transport": self.kind(),
            "disabled": self.disabled,
        })
    }
}

fn string_map(value: Option<&Value>) -> BTreeMap<String, String> {
    value
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                        .map(|s| (k.clone(), s))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn string_vec(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Parse both `.agents/mcp.json` roots and merge in the SQLite-managed servers.
/// Missing files are normal; malformed entries are reported instead of aborting
/// the whole Agent build.
///
/// The `managed` slice carries servers stored in `config.sqlite` (added through
/// the Web admin panel). Precedence is workspace `.agents` > user `.agents` >
/// managed: hand-edited `.agents` files stay authoritative over the panel, and
/// managed rows never write back to disk. A managed server whose name collides
/// with a `.agents` server of the same name is shadowed by that file entry.
pub fn load_configs_with_managed(
    workspace: &Path,
    managed: &[crate::protocol::McpEntry],
) -> (BTreeMap<String, ServerConfig>, Vec<String>) {
    let (mut by_name, mut errors) = {
        let (configs, errs) = load_configs(workspace);
        let map: BTreeMap<String, ServerConfig> =
            configs.into_iter().map(|c| (c.name.clone(), c)).collect();
        (map, errs)
    };
    // Workspace-DB entries shadow `.agents` files of the same name: once an
    // admin "converts" a card, the DB becomes authoritative for that server.
    // The global config.sqlite registry still stays below `.agents` files.
    for entry in managed.iter().filter(|e| e.source == "ws-db") {
        if !entry.enabled {
            by_name.remove(&entry.name);
            continue;
        }
        let mut entry_errors = Vec::new();
        match parse_server_object(&entry.name, "ws-db", &entry.config, &mut entry_errors) {
            Some(transport) => {
                by_name.insert(
                    entry.name.clone(),
                    ServerConfig {
                        name: entry.name.clone(),
                        source: "ws-db",
                        // The DB's `enabled` column is the only on/off switch.
                        // Ignore a stale `disabled` flag from an early import.
                        disabled: false,
                        transport,
                    },
                );
            }
            None => {
                errors.push(format!("MCP `{}` 配置缺少 command 或 url，已跳过", entry.name));
            }
        }
    }
    for entry in managed.iter().filter(|e| e.source != "ws-db") {
        if !entry.enabled || by_name.contains_key(&entry.name) {
            continue;
        }
        let mut entry_errors = Vec::new();
        match parse_server_object(&entry.name, "managed", &entry.config, &mut entry_errors) {
            Some(transport) => {
                by_name.insert(
                    entry.name.clone(),
                    ServerConfig {
                        name: entry.name.clone(),
                        source: "managed",
                        disabled: entry
                            .config
                            .get("disabled")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        transport,
                    },
                );
            }
            None => {
                if entry.config.get("type").and_then(Value::as_str) == Some("sse") {
                    errors.push(format!(
                        "MCP `{}` 使用旧版 SSE transport（需要独立事件通道），暂不支持，已跳过",
                        entry.name
                    ));
                } else {
                    errors.push(format!("MCP `{}` 配置缺少 command 或 url，已跳过", entry.name));
                }
            }
        }
    }
    (by_name, errors)
}

/// Parse one server object into a `Transport`, or `None` when it is not
/// connectable. Used by both the `.agents` file path and the managed rows so
/// the two accept the identical config shape.
fn parse_server_object(
    name: &str,
    _source: &str,
    obj: &Value,
    _errors: &mut Vec<String>,
) -> Option<Transport> {
    let Some(map) = obj.as_object() else { return None };
    let _disabled = map.get("disabled").and_then(Value::as_bool).unwrap_or(false);
    let server_type = map
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if let Some(url) = obj.get("url").and_then(Value::as_str) {
        if server_type == "sse" {
            return None;
        }
        return Some(Transport::Http {
            url: url.to_string(),
            headers: string_map(obj.get("headers")),
        });
    }
    if let Some(command) = obj.get("command").and_then(Value::as_str) {
        return Some(Transport::Stdio {
            command: command.to_string(),
            args: string_vec(obj.get("args")),
            env: string_map(obj.get("env")),
        });
    }
    let _ = name;
    None
}

/// Parse both files. Missing files are normal; malformed entries are reported
/// instead of aborting the whole Agent build.
pub fn load_configs(workspace: &Path) -> (Vec<ServerConfig>, Vec<String>) {
    let mut by_name: BTreeMap<String, ServerConfig> = BTreeMap::new();
    let mut errors = Vec::new();
    for (root, source) in roots(workspace) {
        let path = root.join("mcp.json");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                errors.push(format!("读取 {} 失败：{err}", path.display()));
                continue;
            }
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(err) => {
                errors.push(format!("解析 {} 失败：{err}", path.display()));
                continue;
            }
        };
        // Standard shape is {"mcpServers": {...}}; a bare server map is also
        // accepted for hand-written configs.
        let servers = value
            .get("mcpServers")
            .and_then(Value::as_object)
            .or_else(|| value.as_object())
            .cloned()
            .unwrap_or_default();
        for (name, raw) in servers {
            let Some(obj) = raw.as_object() else { continue };
            let disabled = obj.get("disabled").and_then(Value::as_bool).unwrap_or(false);
            let server_type = obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let transport = if let Some(url) = obj.get("url").and_then(Value::as_str) {
                if server_type == "sse" {
                    errors.push(format!(
                        "MCP `{name}` 使用旧版 SSE transport（需要独立事件通道），暂不支持，已跳过"
                    ));
                    continue;
                }
                Transport::Http {
                    url: url.to_string(),
                    headers: string_map(obj.get("headers")),
                }
            } else if let Some(command) = obj.get("command").and_then(Value::as_str) {
                Transport::Stdio {
                    command: command.to_string(),
                    args: string_vec(obj.get("args")),
                    env: string_map(obj.get("env")),
                }
            } else {
                errors.push(format!("MCP `{name}` 缺少 command 或 url，已跳过"));
                continue;
            };
            by_name.insert(
                name.clone(),
                ServerConfig {
                    name,
                    source,
                    disabled,
                    transport,
                },
            );
        }
    }
    (by_name.into_values().collect(), errors)
}

pub fn configs_view(workspace: &Path) -> (Vec<Value>, Vec<String>) {
    let (configs, errors) = load_configs(workspace);
    (configs.iter().map(ServerConfig::view).collect(), errors)
}

// ---------------------------------------------------------------------------
// JSON-RPC transport
// ---------------------------------------------------------------------------

struct RpcCall {
    payload: String,
    reply: Option<(i64, oneshot::Sender<Result<Value, String>>)>,
}

/// Aborting the pump task drops the `Child`, which was spawned with
/// `kill_on_drop(true)`: an invalidated Agent never leaks MCP subprocesses.
struct DropTask(tokio::task::JoinHandle<()>);

impl Drop for DropTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct StdioEndpoint {
    tx: mpsc::UnboundedSender<RpcCall>,
    _task: DropTask,
}

struct HttpEndpoint {
    url: String,
    headers: BTreeMap<String, String>,
    client: reqwest::Client,
    session: Mutex<Option<String>>,
}

/// reqwest's `Display` only says "error sending request for url (…)"; the real
/// cause (DNS / refused / proxy / TLS) is buried in the `source()` chain, and
/// that is precisely what tells the operator which layer failed.
fn describe_transport(err: &reqwest::Error) -> String {
    let mut text = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(inner) = source {
        text.push_str(" ← ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    text
}

/// Plain-language pointer for the layers that actually break in practice.
fn transport_hint(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if lower.contains("proxy") {
        "请求走了代理，检查 HTTP_PROXY / ALL_PROXY 并用 NO_PROXY 放行该地址"
    } else if lower.contains("refused") || lower.contains("10061") {
        "目标端口拒绝连接：服务没启动、端口写错，或只监听在 127.0.0.1"
    } else if lower.contains("dns") || lower.contains("lookup") {
        "域名解析失败：检查地址拼写或 DNS"
    } else if lower.contains("certificate") || lower.contains("tls") {
        "TLS 握手失败：自签证书需要加入系统信任库"
    } else if lower.contains("reset") || lower.contains("os error 104") {
        "对端重置了连接：MCP 服务在重启、被中间设备拦截，或并发连接过多"
    } else if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("unreachable")
        || lower.contains("10060")
    {
        "连接超时/不可达：检查路由与防火墙，或该地址在 rcode 所在主机上不可达"
    } else {
        "传输层失败（连不上目标），不是 MCP 协议错误"
    }
}

/// A failed HTTP exchange. `session_lost` marks the recoverable case: the
/// server no longer knows our `Mcp-Session-Id`, so a fresh `initialize`
/// followed by one retry is safe (the rejected attempt never reached the tool).
struct HttpError {
    message: String,
    session_lost: bool,
    /// Transport-level failure (connect/reset/read) rather than a JSON-RPC
    /// error: the request may simply not have reached the server.
    transport: bool,
}

impl HttpError {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            session_lost: false,
            transport: false,
        }
    }

    fn transport(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            session_lost: false,
            transport: true,
        }
    }
}

enum Endpoint {
    Stdio(StdioEndpoint),
    Http(HttpEndpoint),
}

pub struct Client {
    endpoint: Endpoint,
    next_id: AtomicI64,
}

impl Client {
    /// Send one JSON-RPC request. `expect = false` is a notification: no id,
    /// no waiter, no response required.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        expect: bool,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = expect.then(|| self.next_id.fetch_add(1, Ordering::SeqCst) + 1);
        let mut message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        if let Some(id) = id {
            message["id"] = json!(id);
        }
        match &self.endpoint {
            Endpoint::Stdio(endpoint) => {
                let payload = format!(
                    "{}\n",
                    serde_json::to_string(&message).map_err(|e| e.to_string())?
                );
                let (sender, receiver) = oneshot::channel();
                let call = RpcCall {
                    payload,
                    reply: id.map(|i| (i, sender)),
                };
                endpoint
                    .tx
                    .send(call)
                    .map_err(|_| "MCP server 进程已退出".to_string())?;
                if !expect {
                    return Ok(Value::Null);
                }
                tokio::time::timeout(timeout, receiver)
                    .await
                    .map_err(|_| format!("MCP `{method}` 超时（{}s）", timeout.as_secs()))?
                    .map_err(|_| "MCP server 进程已退出".to_string())?
            }
            Endpoint::Http(endpoint) => {
                let reply = self
                    .http_call(endpoint, &message, method, expect, timeout)
                    .await?;
                if !expect {
                    return Ok(Value::Null);
                }
                let value = reply.ok_or_else(|| format!("MCP `{method}` 没有返回内容"))?;
                if let Some(err) = value.get("error") {
                    return Err(format!("MCP 错误：{err}"));
                }
                Ok(value.get("result").cloned().unwrap_or(Value::Null))
            }
        }
    }

    /// `initialize` + `notifications/initialized`, shared by the first
    /// handshake and by the session-recovery retry below.
    pub async fn initialize(&self, timeout: Duration) -> Result<Value, String> {
        let result = self
            .request("initialize", initialize_params(), true, timeout)
            .await?;
        // Some servers return 202/204 (or nothing) for notifications; a failure
        // here must not discard an otherwise healthy connection.
        let _ = self
            .request("notifications/initialized", json!({}), false, timeout)
            .await;
        Ok(result)
    }

    /// Handshake a *fresh* HTTP session without routing through `request`, so
    /// the recovery path in `http_call` has no recursive call back into itself.
    async fn initialize_http(
        &self,
        endpoint: &HttpEndpoint,
        timeout: Duration,
    ) -> Result<(), String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": initialize_params(),
        });
        let reply = self
            .http_send(endpoint, &message, "initialize", timeout)
            .await
            .map_err(|err| err.message)?;
        let value = reply.ok_or_else(|| "MCP `initialize` 没有返回内容".to_string())?;
        if let Some(err) = value.get("error") {
            return Err(format!("MCP 错误：{err}"));
        }
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} });
        let _ = self
            .http_send(endpoint, &note, "notifications/initialized", timeout)
            .await;
        Ok(())
    }

    /// One HTTP exchange, with a single re-initialize retry when the server has
    /// dropped our session (it restarted, or expired us). Notifications are not
    /// retried: they carry no reply, and recovering from inside `initialize`'s
    /// own notification would recurse.
    async fn http_call(
        &self,
        endpoint: &HttpEndpoint,
        message: &Value,
        method: &str,
        expect: bool,
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        match self.http_send(endpoint, message, method, timeout).await {
            Ok(reply) => Ok(reply),
            Err(err) if err.session_lost && expect && method != "initialize" => {
                endpoint.forget_session().await;
                self.initialize_http(endpoint, timeout).await?;
                self.http_send(endpoint, message, method, timeout)
                    .await
                    .map_err(|err| err.message)
            }
            // A reset / dropped connect on the way to `initialize` or
            // `tools/list` is worth one retry: both are idempotent, and losing
            // either costs the whole Agent its toolset until a manual reload.
            // `tools/call` is deliberately not retried here — a duplicate
            // execution would be a side effect the model never asked for.
            Err(err) if err.transport && matches!(method, "initialize" | "tools/list") => {
                tokio::time::sleep(Duration::from_millis(400)).await;
                self.http_send(endpoint, message, method, timeout)
                    .await
                    .map_err(|err| err.message)
            }
            Err(err) => Err(err.message),
        }
    }

    async fn http_send(
        &self,
        endpoint: &HttpEndpoint,
        message: &Value,
        method: &str,
        timeout: Duration,
    ) -> Result<Option<Value>, HttpError> {
        tokio::time::timeout(timeout, endpoint.send(message))
            .await
            .map_err(|_| {
                HttpError::plain(format!(
                    "MCP `{method}` 超时（{}s）",
                    timeout.as_secs()
                ))
            })?
    }
}

impl HttpEndpoint {
    /// Drop the cached session id so the next `initialize` starts clean.
    async fn forget_session(&self) {
        *self.session.lock().await = None;
    }

    async fn send(&self, message: &Value) -> Result<Option<Value>, HttpError> {
        let mut request = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .json(message);
        for (key, value) in &self.headers {
            request = request.header(key.as_str(), value.as_str());
        }
        {
            let session = self.session.lock().await;
            if let Some(id) = session.as_deref() {
                request = request.header("Mcp-Session-Id", id.to_string());
            }
        }
        let response = request.send().await.map_err(|e| {
            let detail = describe_transport(&e);
            let hint = transport_hint(&detail);
            HttpError::transport(format!("MCP HTTP 请求失败：{detail}（{hint}）"))
        })?;
        let status = response.status();
        let is_sse = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.contains("text/event-stream"))
            .unwrap_or(false);
        if let Some(id) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session.lock().await = Some(id.to_string());
        }
        let body = response
            .text()
            .await
            .map_err(|e| HttpError::plain(format!("读取 MCP 响应失败：{e}")))?;
        if !status.is_success() {
            let brief: String = body.chars().take(200).collect();
            // 404/410 (and 4xx payloads that talk about a session) mean the
            // server forgot us rather than that the URL is wrong. Clear the
            // stale id here so the recovery handshake starts from scratch.
            let session_lost = matches!(status.as_u16(), 404 | 410)
                || (status.is_client_error()
                    && body.to_ascii_lowercase().contains("session"));
            if session_lost {
                self.forget_session().await;
            }
            return Err(HttpError {
                message: format!("MCP HTTP {status}: {brief}"),
                session_lost,
                transport: false,
            });
        }
        if body.trim().is_empty() {
            return Ok(None);
        }
        if is_sse {
            parse_sse(&body).map_err(|e| HttpError::plain(e))
        } else {
            serde_json::from_str::<Value>(&body)
                .map(Some)
                .map_err(|e| HttpError::plain(format!("MCP 响应不是合法 JSON：{e}")))
        }
    }
}

/// Streamable HTTP may answer with an SSE event stream; keep the last frame
/// that actually carries a JSON-RPC result/error (other frames are keep-alives
/// or server notifications).
fn parse_sse(body: &str) -> Result<Option<Value>, String> {
    let mut frames: Vec<Value> = Vec::new();
    let mut data = String::new();
    // The trailing empty line guarantees a final flush even when the server
    // omits the blank separator after its last frame.
    for line in body.lines().chain(std::iter::once("")) {
        if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.trim_start());
        } else if line.trim().is_empty() && !data.is_empty() {
            if let Ok(value) = serde_json::from_str::<Value>(&data) {
                frames.push(value);
            }
            data.clear();
        }
    }
    Ok(frames.into_iter().rev().find(|value| {
        value.get("result").is_some()
            || value.get("error").is_some()
            || value.get("method").is_some()
    }))
}

fn build_process(
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> tokio::process::Command {
    #[cfg(windows)]
    let mut cmd = {
        let lower = command.to_ascii_lowercase();
        if lower.ends_with(".exe") || lower.ends_with(".cmd") || lower.ends_with(".bat") {
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(args);
            cmd
        } else {
            // npm/npx/uvx shims are .cmd files on Windows; CreateProcess
            // cannot execute them directly, so go through cmd.exe /C.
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
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd
}

fn spawn_stdio(
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<StdioEndpoint, String> {
    let mut child = build_process(command, args, env, cwd)
        .spawn()
        .map_err(|e| format!("启动 MCP server `{command}` 失败：{e}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "MCP stdin 不可用".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "MCP stdout 不可用".to_string())?;
    let stderr = child.stderr.take();
    let (tx, mut rx) = mpsc::unbounded_channel::<RpcCall>();
    let server_label = command.to_string();

    let task = tokio::spawn(async move {
        // Held until this task is aborted, so the child is killed exactly when
        // the owning Agent is dropped.
        let _child = child;
        if let Some(stderr) = stderr {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!("[mcp:stderr] {line}");
                }
            });
        }
        let mut reader = BufReader::new(stdout).lines();
        let mut pending: HashMap<i64, oneshot::Sender<Result<Value, String>>> = HashMap::new();
        loop {
            tokio::select! {
                call = rx.recv() => {
                    let Some(call) = call else { break };
                    if stdin.write_all(call.payload.as_bytes()).await.is_err()
                        || stdin.flush().await.is_err() {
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
                                tracing::debug!("[mcp:{server_label}] ignored non-JSON line: {line}");
                                continue;
                            };
                            // Notifications from the server have no id.
                            let Some(id) = value.get("id").and_then(Value::as_i64) else { continue };
                            if let Some(sender) = pending.remove(&id) {
                                let answer = match value.get("error") {
                                    Some(err) => Err(format!("MCP 错误：{err}")),
                                    None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
                                };
                                let _ = sender.send(answer);
                            }
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }
        for (_, sender) in pending {
            let _ = sender.send(Err("MCP server 进程已退出".into()));
        }
    });

    Ok(StdioEndpoint {
        tx,
        _task: DropTask(task),
    })
}

fn build_client(config: &ServerConfig, cwd: &Path) -> Result<Arc<Client>, String> {
    let endpoint = match &config.transport {
        Transport::Stdio {
            command,
            args,
            env,
        } => Endpoint::Stdio(spawn_stdio(command, args, env, cwd)?),
        Transport::Http { url, headers } => Endpoint::Http(HttpEndpoint {
            url: url.clone(),
            headers: headers.clone(),
            client: reqwest::Client::builder()
                .timeout(HTTP_TIMEOUT)
                .build()
                .map_err(|e| format!("构造 MCP HTTP client 失败：{e}"))?,
            session: Mutex::new(None),
        }),
    };
    Ok(Arc::new(Client {
        endpoint,
        next_id: AtomicI64::new(0),
    }))
}

// ---------------------------------------------------------------------------
// connecting / tool discovery
// ---------------------------------------------------------------------------

struct ToolSpec {
    server: String,
    name: String,
    description: String,
    schema: Value,
    client: Arc<Client>,
}

async fn handshake(
    config: &ServerConfig,
    cwd: &Path,
    timeout: Duration,
) -> Result<(Arc<Client>, Vec<ToolSpec>), String> {
    let client = build_client(config, cwd)?;
    client.initialize(timeout).await?;
    let listed = client.request("tools/list", json!({}), true, timeout).await?;
    let tools = listed
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|tool| {
            let name = tool.get("name")?.as_str()?.to_string();
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let schema = tool
                .get("inputSchema")
                .cloned()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            Some(ToolSpec {
                server: config.name.clone(),
                name,
                description,
                schema,
                client: client.clone(),
            })
        })
        .collect();
    Ok((client, tools))
}

async fn connect_one(
    config: ServerConfig,
    cwd: PathBuf,
    timeout: Duration,
) -> (Vec<ToolSpec>, Value) {
    let mut report = config.view();
    if config.disabled {
        report["status"] = json!("disabled");
        report["tools"] = json!(0);
        return (Vec::new(), report);
    }
    match handshake(&config, &cwd, timeout).await {
        Ok((client, specs)) => {
            // Each spec holds its own Arc clone. Dropping the original is
            // harmless when tools exist; with zero tools it also stops the
            // subprocess we just started instead of leaking it.
            drop(client);
            report["status"] = json!("ok");
            report["tools"] = json!(specs.len());
            (specs, report)
        }
        Err(err) => {
            tracing::warn!("MCP server `{}` unavailable: {err}", config.name);
            report["status"] = json!("error");
            report["tools"] = json!(0);
            report["error"] = json!(err);
            (Vec::new(), report)
        }
    }
}

/// Connect all servers in parallel; one broken server never blocks the rest.
/// This variant merges the admin-managed MCP rows from `config.sqlite` on top
/// of the file-based discovery (workspace > user > managed).
pub async fn connect_servers_with_managed(
    workspace: &Path,
    timeout: Duration,
    managed: &[crate::protocol::McpEntry],
) -> (Vec<McpTool>, Vec<Value>, Vec<String>) {
    let (map, mut errors) = load_configs_with_managed(workspace, managed);
    let configs: Vec<ServerConfig> = map.into_values().collect();
    let cwd = workspace.to_path_buf();
    let results = futures_util::future::join_all(configs.into_iter().map(|config| {
        let cwd = cwd.clone();
        async move { connect_one(config, cwd, timeout).await }
    }))
    .await;

    let mut specs = Vec::new();
    let mut reports = Vec::new();
    for (part, report) in results {
        if let Some(err) = report.get("error").and_then(Value::as_str) {
            errors.push(format!("MCP `{}`: {err}", report["name"].as_str().unwrap_or("?")));
        }
        specs.extend(part);
        reports.push(report);
    }

    let mut used = HashSet::new();
    let tools = specs
        .into_iter()
        .map(|spec| McpTool::new(exposed_name(&spec.server, &spec.name, &mut used), spec))
        .collect();
    (tools, reports, errors)
}

/// One-shot `tools/list` for the capabilities panel: connects to a single
/// named server, lists its tools, then drops the connection again (a stdio
/// child is killed by the drop, an HTTP session just goes away). This is the
/// on-demand path behind `POST /api/agents/mcp-tools` — `GET /api/agents`
/// stays process-free.
pub async fn list_server_tools(
    workspace: &Path,
    server: &str,
    managed: &[crate::protocol::McpEntry],
    timeout: Duration,
) -> Result<Vec<Value>, String> {
    // Include DB-backed servers: a card converted into the workspace DB no
    // longer has a `.agents/mcp.json` entry to probe.
    let (configs, _) = load_configs_with_managed(workspace, managed);
    let config = configs
        .get(server)
        .cloned()
        .ok_or_else(|| format!("MCP `{server}` 未在 mcp.json 或工作区数据库中配置"))?;
    if config.disabled {
        return Err(format!("MCP `{server}` 已禁用，启用后再试"));
    }
    let (client, specs) = handshake(&config, workspace, timeout).await?;
    let mut used = HashSet::new();
    let tools = specs
        .iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "exposed": exposed_name(&spec.server, &spec.name, &mut used),
                "description": spec.description,
            })
        })
        .collect();
    // Drop both holders so the subprocess from this probe is reaped instead
    // of lingering until the next agent rebuild.
    drop(client);
    drop(specs);
    Ok(tools)
}

/// OpenAI-compatible tool names: `[A-Za-z0-9_-]`, <= 64 chars, unique.
fn sanitize(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

fn exposed_name(server: &str, tool: &str, used: &mut HashSet<String>) -> String {
    let mut base = format!("mcp_{}_{}", sanitize(server), sanitize(tool));
    base.truncate(64);
    let mut candidate = base.clone();
    let mut suffix = 2u32;
    while used.contains(&candidate) {
        let tail = format!("_{suffix}");
        let cut = 64usize.saturating_sub(tail.len()).min(base.len());
        candidate = format!("{}{tail}", &base[..cut]);
        suffix += 1;
    }
    used.insert(candidate.clone());
    candidate
}

// ---------------------------------------------------------------------------
// AgentTool adapter
// ---------------------------------------------------------------------------

pub struct McpTool {
    schema: Tool,
    original_name: String,
    client: Arc<Client>,
}

impl McpTool {
    fn new(name: String, spec: ToolSpec) -> Self {
        let description = if spec.description.trim().is_empty() {
            format!("MCP tool `{}/{}`", spec.server, spec.name)
        } else {
            format!("[MCP: {}] {}", spec.server, spec.description)
        };
        Self {
            schema: Tool {
                name,
                description,
                parameters: Schema::new(spec.schema),
                constrained_sampling: None,
            },
            original_name: spec.name,
            client: spec.client,
        }
    }

    pub fn name(&self) -> String {
        self.schema.name.clone()
    }
}

fn content_to_text(result: &Value) -> String {
    let Some(items) = result.get("content").and_then(Value::as_array) else {
        return serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
    };
    let mut parts = Vec::new();
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => parts.push(
                item.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
            Some("image") => parts.push("[image content omitted]".into()),
            _ => parts.push(serde_json::to_string(item).unwrap_or_default()),
        }
    }
    if parts.is_empty() {
        "(MCP 工具无输出)".into()
    } else {
        parts.join("\n")
    }
}

#[async_trait]
impl AgentTool for McpTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        &self.schema.name
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let call = self.client.request(
            "tools/call",
            json!({ "name": self.original_name, "arguments": params }),
            true,
            MCP_CALL_TIMEOUT,
        );
        let result = tokio::select! {
            outcome = call => outcome.map_err(AgentError::Tool)?,
            _ = signal.cancelled() => {
                return Err(AgentError::Tool("MCP 工具调用已中断".into()));
            }
        };
        // `isError` is surfaced as text, not `Err`: the model should see the
        // failure and adapt instead of triggering an error/retry loop.
        let failed = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = content_to_text(&result);
        Ok(AgentToolResult::text(if failed {
            format!("MCP 工具返回错误：\n{text}")
        } else {
            text
        }))
    }
}
