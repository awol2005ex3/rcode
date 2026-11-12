//! Session = one rpi `Agent` + an append-only event log + an approval broker.
//!
//! Context resume uses `AgentBuilder::messages(..)` over the persisted
//! `Vec<AgentMessage>`; the Web-facing replay uses the JSONL event log.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use rpi_agent::{Agent, AgentBuilder, AgentEvent, AgentMessage, StreamFn, stream_fn};
use rpi_ai::event_stream::create_assistant_message_event_stream;
use rpi_ai::providers::faux::{FauxProvider, FauxScript};
use rpi_ai::providers::openai_completions::OpenAiCompletionsProvider;
use rpi_ai::{
    Api, AssistantMessageEvent, Content, Context as AiContext, Model, Provider,
    SimpleStreamOptions, UserContent,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock};

use crate::events::{ApprovalBroker, EventBus, SharedApprovals, SharedBus, ToolTimings};
use crate::faux::demo_steps;
use crate::protocol::{AppConfig, SessionMeta};
use crate::store::WorkspaceDb;
use crate::tools::{ToolRuntime, build_tools, shell_kind};

pub type SharedConfig = Arc<AsyncRwLock<AppConfig>>;
pub type SharedFlag = Arc<AtomicBool>;

pub struct Session {
    pub meta: SessionMeta,
    pub title: RwLock<String>,
    pub bus: SharedBus,
    pub approvals: SharedApprovals,
    pub timings: Arc<ToolTimings>,
    /// Per-workspace SQLite handle; also tells the API where to delete/rename.
    pub store: Arc<WorkspaceDb>,
    /// This session's own workspace root (not the globally active one).
    pub workspace_path: PathBuf,
    agent: AsyncMutex<Option<Arc<Agent>>>,
    running: AtomicBool,
    /// After a cancel, suppress the agent loop's tail events so the transcript
    /// ends at the interruption instead of replaying empty wrap-up turns.
    cancel_requested: AtomicBool,
    config: SharedConfig,
    auto_approve: SharedFlag,
    /// Per-session faux script. `FauxScript` shares its step queue across
    /// clones, so resetting it here also resets the provider's view.
    script: FauxScript,
}

impl Session {
    pub fn new(
        store: Arc<WorkspaceDb>,
        meta: SessionMeta,
        config: SharedConfig,
        auto_approve: SharedFlag,
    ) -> Arc<Self> {
        let bus = Arc::new(EventBus::open(store.clone(), &meta.id));
        let workspace_path = PathBuf::from(&meta.workspace);
        Arc::new(Self {
            title: RwLock::new(meta.title.clone()),
            meta,
            bus,
            approvals: Arc::new(ApprovalBroker::default()),
            timings: Arc::new(ToolTimings::default()),
            store,
            workspace_path,
            agent: AsyncMutex::new(None),
            running: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            config,
            auto_approve,
            script: FauxScript::new(),
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn current_title(&self) -> String {
        self.title.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn rename(&self, title: String) {
        *self.title.write().unwrap_or_else(|e| e.into_inner()) = title.clone();
        let _ = self.store.rename(&self.meta.id, &title);
    }

    /// Drop the cached Agent so the next prompt picks up a changed config.
    pub async fn invalidate(&self) {
        let mut guard = self.agent.lock().await;
        if let Some(agent) = guard.take() {
            if !self.bus.is_deleted() {
                let _ = self.store.save_messages(&self.meta.id, &agent.state().messages);
            }
        }
    }

    pub async fn cancel(&self) {
        {
            let mut guard = self.agent.lock().await;
            if let Some(agent) = guard.take() {
                agent.abort();
                let _ = self.store.save_messages(&self.meta.id, &agent.state().messages);
            }
        }
        self.cancel_requested.store(true, Ordering::SeqCst);
        self.approvals.reject_all();
        self.bus.emit("cancelled", json!({ "text": "用户中断了本次运行" }));
    }

    pub async fn run_prompt(self: &Arc<Self>, text: String) -> Result<()> {
        if self.running.swap(true, Ordering::SeqCst) {
            bail!("该会话正在运行中，请先等待或点击中断");
        }
        self.cancel_requested.store(false, Ordering::SeqCst);
        let result = self.do_run(text).await;
        self.running.store(false, Ordering::SeqCst);
        result
    }

    async fn do_run(self: &Arc<Self>, text: String) -> Result<()> {
        let cfg = self.config.read().await.clone();
        if cfg.provider == "faux" {
            self.script.set_responses(demo_steps(&text));
        }

        let agent = self.get_agent().await?;
        let mut rx = agent.subscribe(); // must subscribe BEFORE prompt()
        self.bus.emit(
            "user_message",
            json!({ "text": text, "provider": cfg.provider, "model": if cfg.provider == "faux" { "faux-script" } else { &cfg.model_id } }),
        );
        let connect_secs = cfg.connect_timeout_secs;
        let connect_timeout = Duration::from_secs(connect_secs);
        self.bus.emit("status", json!({
            "state": "running",
            "text": format!("连接模型中（{connect_secs}s 超时）")
        }));

        let runner = agent.clone();
        let prompt_text = text.clone();
        let mut handle = Box::pin(tokio::spawn(async move { runner.prompt(prompt_text).await }));
        let mut prompt_finished = false;

        // A dead endpoint (unreachable host, wrong base URL, hung gateway)
        // must never leave the UI spinning. This watchdog is armed at the
        // start of the run and disarmed by the first real model event. Tool
        // approvals are safe: by then the model has already responded.
        let mut deadline = tokio::time::Instant::now() + connect_timeout;
        let mut model_responded = false;
        let mut announced = false;

        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline), if !model_responded => {
                    self.cancel_requested.store(true, Ordering::SeqCst);
                    agent.abort();
                    self.approvals.reject_all();
                    self.bus.emit("error", json!({
                        "message": format!(
                            "连接模型超时（{connect_secs}s 内无任何响应），已停止本次运行。请检查 Base URL / 模型 ID / API Key / 网络，或在设置中调大「首次连接超时」。"
                        )
                    }));
                    self.bus.emit("status", json!({ "state": "idle", "text": "连接超时，已停止" }));
                    break;
                }
                received = rx.recv() => {
                    match received {
                        Ok(ev) => {
                            let terminal = ev.is_terminal();
                            if matches!(&ev, AgentEvent::RetryScheduled { .. }) {
                                // A retry is a fresh request: give it a full window.
                                deadline = tokio::time::Instant::now() + connect_timeout;
                            } else if !model_responded && counts_as_model_response(&ev) {
                                model_responded = true;
                            }
                            if !self.cancel_requested.load(Ordering::SeqCst) {
                                if model_responded && !announced {
                                    announced = true;
                                    self.bus.emit("status", json!({ "state": "running", "text": "Agent 运行中" }));
                                }
                                map_agent_event(&self.bus, &self.timings, ev);
                            }
                            if terminal { break; }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            self.bus.emit("status", json!({
                                "state": "running",
                                "text": format!("事件缓冲溢出，跳过 {skipped} 条")
                            }));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                joined = &mut handle, if !prompt_finished => {
                    prompt_finished = true;
                    match joined {
                        Ok(Err(err)) => {
                            self.bus.emit("error", json!({ "message": format!("{err:?}") }));
                        }
                        Err(err) => {
                            self.bus.emit("error", json!({ "message": format!("agent task failed: {err}") }));
                        }
                        Ok(Ok(())) => {}
                    }
                }
            }
            if prompt_finished && rx.is_empty() {
                break;
            }
        }
        // Only await when select! has not already driven the JoinHandle to
        // completion: polling a finished JoinHandle panics inside tokio.
        if !prompt_finished {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }

        if !self.bus.is_deleted() {
            let messages = agent.state().messages;
            self.store.save_messages(&self.meta.id, &messages)?;
            self.bus.emit("status", json!({ "state": "idle", "text": "空闲" }));
        }
        Ok(())
    }

    async fn get_agent(&self) -> Result<Arc<Agent>> {
        let mut guard = self.agent.lock().await;
        if let Some(agent) = guard.as_ref() {
            return Ok(agent.clone());
        }
        let agent = self.build_agent().await?;
        *guard = Some(agent.clone());
        Ok(agent)
    }

    async fn build_agent(&self) -> Result<Arc<Agent>> {
        let cfg = self.config.read().await.clone();
        // Tools always run in the workspace this session belongs to, even when
        // the globally active workspace points somewhere else.
        let workspace = self.workspace_path.clone();

        let (provider, model): (Arc<dyn Provider>, Model) = if cfg.provider == "faux" {
            let provider: Arc<dyn Provider> = FauxProvider::new(self.script.clone());
            let model = provider.models()[0].clone();
            (provider, model)
        } else {
            let mut model = Model::new(
                cfg.model_id.clone(),
                cfg.model_id.clone(),
                Api::OpenaiCompletions,
                "openai-compatible",
                cfg.base_url.clone(),
            );
            model.context_window = 128_000;
            model.max_tokens = 8192;
            // reqwest's per-request `timeout` covers the whole streamed body,
            // so it cannot be shortened without truncating long replies.
            // `connect_timeout` bounds the TCP/TLS handshake instead; the
            // session watchdog bounds the wait for the first model event.
            let client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs))
                .build()?;
            let provider = OpenAiCompletionsProvider::with_models(
                "openai-compatible",
                if cfg.api_key.is_empty() {
                    None
                } else {
                    Some(cfg.api_key.clone())
                },
                client,
                vec![model.clone()],
            );
            (Arc::new(provider) as Arc<dyn Provider>, model)
        };

        let runtime = ToolRuntime {
            bus: self.bus.clone(),
            approvals: self.approvals.clone(),
            workspace,
            auto_approve: self.auto_approve.clone(),
        };
        let tools = build_tools(&runtime);
        let messages = self
            .store
            .read_messages(&self.meta.id)
            .unwrap_or_default();

        let agent = AgentBuilder::new()
            .model(model)
            .system_prompt(format!("{}\n{}", cfg.system_prompt, shell_kind().hint()))
            .tools(tools)
            .messages(messages)
            .stream_fn(make_stream_fn(
                provider,
                Duration::from_secs(cfg.stream_idle_timeout_secs),
            ))
            .session_id(self.meta.id.clone())
            .build()
            .map_err(|e| anyhow!("build rpi agent failed: {e:?}"))?;
        Ok(Arc::new(agent))
    }
}

/// Bridge rpi-ai's async `Provider::stream_simple` to rpi-agent's synchronous
/// `StreamFn` contract: return a fresh consumer immediately and forward events
/// from a spawned task.
///
/// `rpi-agent` leaves `SimpleStreamOptions` at the library defaults (600s
/// request / 300s idle). Override the idle watchdog here so a gateway that
/// accepts the connection but never streams a byte terminates with a provider
/// `Error` event instead of hanging. `opts.signal` is the agent's abort token,
/// so `Session`'s connect watchdog also cancels the in-flight HTTP request.
fn make_stream_fn(provider: Arc<dyn Provider>, stream_idle_timeout: Duration) -> StreamFn {
    stream_fn(
        move |model: &Model, ctx: &AiContext, opts: &SimpleStreamOptions| {
            let (mut producer, stream) = create_assistant_message_event_stream();
            let provider = provider.clone();
            let model = model.clone();
            let ctx = ctx.clone();
            let mut opts = opts.clone();
            opts.stream_idle_timeout = Some(stream_idle_timeout);
            opts.max_retries = Some(0);
            tokio::spawn(async move {
                let mut source = provider.stream_simple(&model, &ctx, &opts).await;
                while let Some(event) = source.next().await {
                    if !producer.push(event).await {
                        break;
                    }
                }
            });
            stream
        },
    )
}

/// Only a real model response disarms the connect watchdog: `TurnStart` and
/// user `MessageStart` are emitted before the HTTP request completes.
fn counts_as_model_response(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::MessageStart { message, .. } | AgentEvent::MessageEnd { message, .. } => {
            !matches!(message, AgentMessage::User(_))
        }
        AgentEvent::MessageUpdate { .. }
        | AgentEvent::ToolExecutionStart { .. }
        | AgentEvent::AgentEnd { .. } => true,
        _ => false,
    }
}

fn message_kind(message: &AgentMessage) -> &'static str {
    match message {
        AgentMessage::User(_) => "user",
        AgentMessage::Assistant(_) => "assistant",
        AgentMessage::ToolResult(_) => "tool_result",
        AgentMessage::Custom(_) => "custom",
    }
}

fn message_text(message: &AgentMessage) -> String {
    match message {
        AgentMessage::User(user) => match &user.content {
            UserContent::Text(text) => text.clone(),
            UserContent::Blocks(blocks) => Content::text_only(blocks, "\n"),
        },
        AgentMessage::Assistant(assistant) => Content::text_only(&assistant.content, "\n"),
        AgentMessage::ToolResult(result) => Content::text_only(&result.content, "\n"),
        AgentMessage::Custom(custom) => Content::text_only(&custom.content, "\n"),
    }
}

/// Translate `rpi_agent::AgentEvent` (not `Serialize`) into the wire envelope.
fn map_agent_event(bus: &SharedBus, timings: &ToolTimings, event: AgentEvent) {
    use AgentEvent::*;
    match event {
        AgentStart => {
            bus.emit("agent_start", json!({}));
        }
        TurnStart => {
            bus.emit("turn_start", json!({}));
        }
        TurnEnd { pending_messages, .. } => {
            bus.emit("turn_end", json!({ "pending": pending_messages }));
        }
        MessageStart { message, .. } => {
            if matches!(message, AgentMessage::User(_)) {
                return; // emitted explicitly as `user_message`
            }
            bus.emit(
                "message_start",
                json!({
                    "kind": message_kind(&message),
                    "text": message_text(&message),
                    "json": serde_json::to_value(&message).unwrap_or(Value::Null),
                }),
            );
        }
        MessageUpdate {
            assistant_message_event,
            ..
        } => match assistant_message_event {
            AssistantMessageEvent::TextDelta { delta, content_index, .. } => {
                bus.emit("message_delta", json!({ "delta": delta, "index": content_index }));
            }
            AssistantMessageEvent::ThinkingDelta { delta, content_index, .. } => {
                bus.emit("thinking_delta", json!({ "delta": delta, "index": content_index }));
            }
            AssistantMessageEvent::Error { error, .. } => {
                bus.emit(
                    "error",
                    json!({ "message": error.error_message.unwrap_or_else(|| "模型返回错误".into()) }),
                );
            }
            _ => {}
        },
        MessageEnd { message, .. } => {
            if matches!(message, AgentMessage::User(_)) {
                return;
            }
            bus.emit(
                "message_end",
                json!({
                    "kind": message_kind(&message),
                    "text": message_text(&message),
                    "json": serde_json::to_value(&message).unwrap_or(Value::Null),
                }),
            );
        }
        ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => {
            timings.start(&tool_call_id);
            bus.emit(
                "tool_start",
                json!({ "id": tool_call_id, "name": tool_name, "args": args }),
            );
        }
        ToolExecutionUpdate {
            tool_call_id,
            partial_result,
            ..
        } => {
            bus.emit(
                "tool_update",
                json!({
                    "id": tool_call_id,
                    "partial": serde_json::to_value(partial_result.as_ref()).unwrap_or(Value::Null),
                }),
            );
        }
        ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            is_error,
        } => {
            let duration_ms = timings.finish(&tool_call_id);
            bus.emit(
                "tool_end",
                json!({
                    "id": tool_call_id,
                    "name": tool_name,
                    "result": serde_json::to_value(&result).unwrap_or(Value::Null),
                    "is_error": is_error,
                    "duration_ms": duration_ms,
                }),
            );
        }
        AgentEnd { messages } => {
            bus.emit("agent_end", json!({ "message_count": messages.len() }));
        }
        RetryScheduled {
            attempt,
            max_retries,
            delay_ms,
            error,
        } => {
            bus.emit(
                "status",
                json!({
                    "state": "retry",
                    "text": format!("请求失败，{delay_ms}ms 后重试 {attempt}/{max_retries}：{error}")
                }),
            );
        }
    }
}
