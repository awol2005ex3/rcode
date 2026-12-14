//! Session = one rpi `Agent` + an append-only event log + an approval broker.
//!
//! Context resume uses `AgentBuilder::messages(..)` over the persisted
//! `Vec<AgentMessage>`; the Web-facing replay uses the JSONL event log.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use rpi_agent::{Agent, AgentBuilder, AgentEvent, AgentMessage, StreamFn, stream_fn};
use rpi_ai::event_stream::create_assistant_message_event_stream;
use rpi_ai::providers::faux::{FauxProvider, FauxScript};
use rpi_ai::providers::openai_completions::OpenAiCompletionsProvider;
use rpi_ai::model::{MaxTokensField, OpenaiCompletionsCompat, OpenaiThinkingFormat};
use rpi_ai::types::{ImageContentType, StopReason};
use rpi_ai::{
    Api, AssistantMessageEvent, Content, Context as AiContext, ImageContent,
    InputModality, Message as AiMessage, Model, Provider, SimpleStreamOptions, StreamingProtocolCompat,
    ThinkingLevel, UserContent, UserMessage,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock};

use crate::auth::Principal;
use crate::events::{
    ApprovalBroker, EventBus, QuestionBroker, SharedApprovals, SharedBus, SharedQuestions,
    ToolTimings,
};
use crate::faux::demo_steps;
use crate::protocol::{
    AppConfig, BASELINE_SYSTEM_PROMPT, PromptImage, SessionMeta, clamp_max_tokens, now_ms,
};
use crate::store::{GlobalDb, WorkspaceDb};
use crate::tools::{ToolRuntime, build_tools, shell_kind};

pub type SharedConfig = Arc<AsyncRwLock<AppConfig>>;
pub type SharedFlag = Arc<AtomicBool>;

/// Hard-coded capacity of the openai-compatible model (`build_agent`). Shared
/// with the compaction trigger, which measures against the same window.
pub const MODEL_CONTEXT_WINDOW: u64 = 128_000;

/// RAII guard for an in-flight prompt run. Clears `running` and the stored task
/// handle when dropped, no matter how the run ends (normal return, early bail,
/// panic, or a force-abort from `cancel()`). Without it, an aborted or panicking
/// task would leave `running` stuck true, and every page refresh would replay
/// the session as still running.
struct RunGuard(Arc<Session>);

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::SeqCst);
        if let Ok(mut slot) = self.0.run_handle.lock() {
            *slot = None;
        }
    }
}

pub struct Session {
    pub meta: SessionMeta,
    pub title: RwLock<String>,
    pub bus: SharedBus,
    pub approvals: SharedApprovals,
    /// Waiters for `ask_user_question`, resolved through POST /answer.
    pub questions: SharedQuestions,
    pub timings: Arc<ToolTimings>,
    /// Per-workspace SQLite handle; also tells the API where to delete/rename.
    pub store: Arc<WorkspaceDb>,
    /// User-global config DB (memories + settings). Needed so the memory tools
    /// can read/write the "global" scope shared across all workspaces.
    pub global: Arc<GlobalDb>,
    /// This session's own workspace root (not the globally active one).
    pub workspace_path: PathBuf,
    agent: AsyncMutex<Option<Arc<Agent>>>,
    running: AtomicBool,
    /// Handle to the in-flight prompt task. `cancel()` uses it as a last-resort
    /// force-abort when cooperative cancellation (`agent.abort()`, which only
    /// takes effect at tool / model boundaries) cannot unstick a run that is
    /// blocked inside a long tool call or MCP request. A std (non-async) mutex:
    /// both `cancel()` and the aborted task's teardown (`RunGuard::drop`, which
    /// runs in sync code) must be able to touch it without awaiting, so neither
    /// can block the other across an await.
    run_handle: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// After a cancel, suppress the agent loop's tail events so the transcript
    /// ends at the interruption instead of replaying empty wrap-up turns.
    cancel_requested: AtomicBool,
    /// Absolute unix-ms deadline by which the first model event must arrive.
    /// `0` means "not set" and the local watchdog deadline applies. Every retry
    /// pushes it out by (backoff + a full connect window) so waiting for a
    /// configured retry is never mistaken for a hung endpoint.
    first_event_deadline_ms: Arc<AtomicU64>,
    config: SharedConfig,
    /// Profile resolved for the identity that submitted the current run.
    /// Kept here because `build_agent()` reads it after the API handler has
    /// returned; `None` means "use the global shared config" (legacy).
    config_override: AsyncMutex<Option<AppConfig>>,
    /// Per-session faux script. `FauxScript` shares its step queue across
    /// clones, so resetting it here also resets the provider's view.
    script: FauxScript,
    pub auto_approve: SharedFlag,
    /// Managed MCP servers this session may load. Written once at construction
    /// time by the API layer; read by `build_agent()`.
    managed_mcp: AsyncRwLock<Vec<crate::protocol::McpEntry>>,
    /// Managed Skills this session may load. Same lifecycle.
    managed_skills: AsyncRwLock<Vec<crate::skills::Skill>>,
    /// Consecutive summarizer failures. Past `MAX_CONSECUTIVE_COMPACTION_FAILURES`
    /// the model call is skipped and only the local compaction layers run, so a
    /// broken summarizer cannot cost one doomed call per prompt.
    compaction_failures: AtomicU64,
}

impl Session {
    pub fn new(
        store: Arc<WorkspaceDb>,
        global: Arc<GlobalDb>,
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
            questions: Arc::new(QuestionBroker::default()),
            timings: Arc::new(ToolTimings::default()),
            store,
            global,
            workspace_path,
            agent: AsyncMutex::new(None),
            run_handle: std::sync::Mutex::new(None),
            running: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            first_event_deadline_ms: Arc::new(AtomicU64::new(0)),
            config,
            config_override: AsyncMutex::new(None),
            auto_approve,
            script: FauxScript::new(),
            managed_mcp: AsyncRwLock::new(Vec::new()),
            managed_skills: AsyncRwLock::new(Vec::new()),
            compaction_failures: AtomicU64::new(0),
        })
    }

    /// Set the managed capabilities this session may load. Called by the API
    /// layer right after construction with the workspace-DB entries plus the
    /// global registry entries this identity is allowed to use.
    pub async fn set_managed_capabilities(
        &self,
        mcp: Vec<crate::protocol::McpEntry>,
        skills: Vec<crate::skills::Skill>,
    ) {
        *self.managed_mcp.write().await = mcp;
        *self.managed_skills.write().await = skills;
    }

    /// Resolve what this identity may load: workspace-DB capabilities (apply to
    /// every session in that workspace) plus global admin-panel capabilities
    /// (subject to per-user grants). Called per prompt before the first one
    /// wins, so a live admin edit does not affect a session already in flight.
    /// Within each list the workspace entry comes first — on a name collision
    /// it wins over the global registry, while `.agents` files still win over
    /// both (invariant 23).
    pub async fn resolve_managed_capabilities(
        &self,
        state: &crate::api::AppState,
        user: &Principal,
    ) {
        let enforced = state.auth.read().await.enabled;
        let is_admin = !enforced || user.is_admin();
        // Already provisioned for this session — leave it alone.
        if !self.managed_mcp.read().await.is_empty() || !self.managed_skills.read().await.is_empty() {
            return;
        }
        let mut mcp: Vec<crate::protocol::McpEntry> = Vec::new();
        let mut skills: Vec<crate::skills::Skill> = Vec::new();

        // Workspace DB first: more specific than the global registry.
        for entry in self.store.ws_mcp_list().unwrap_or_default() {
            if !entry.enabled {
                continue;
            }
            mcp.push(crate::protocol::McpEntry {
                id: entry.id,
                name: entry.name,
                config: entry.config,
                source: "ws-db".to_string(),
                enabled: true,
                active_version: entry.active_version,
                updated_at: entry.updated_at,
            });
        }
        for entry in self.store.ws_skill_list().unwrap_or_default() {
            if !entry.enabled {
                continue;
            }
            let dir = std::path::PathBuf::from(&entry.dir);
            skills.push(crate::skills::Skill {
                name: entry.name,
                description: entry.description,
                body: entry.body,
                dir: dir.clone(),
                file: dir.join("SKILL.md"),
                source: "ws-db",
            });
        }

        let allowed_mcp = state.global.grants_for_user(&user.username, "mcp").unwrap_or_default();
        let allowed_skill = state.global.grants_for_user(&user.username, "skill").unwrap_or_default();
        mcp.extend(
            state
                .global
                .mcp_list()
                .unwrap_or_default()
                .into_iter()
                .filter(|m| m.enabled && (is_admin || allowed_mcp.iter().any(|id| id == &m.id))),
        );
        for entry in state.global.skills_list().unwrap_or_default() {
            if !entry.enabled || (!is_admin && !allowed_skill.iter().any(|id| id == &entry.id)) {
                continue;
            }
            if let Ok(Some(body)) = state.global.skill_version_body(&entry.id, entry.active_version) {
                let path = std::path::PathBuf::from(&entry.path);
                skills.push(crate::skills::Skill {
                    name: entry.name.clone(),
                    description: entry.description.clone(),
                    body,
                    dir: path.clone(),
                    file: path.join("SKILL.md"),
                    source: "managed",
                });
            }
        }
        self.set_managed_capabilities(mcp, skills).await;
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
    /// Also clear the resolved capability lists: `resolve_managed_capabilities`
    /// is first-write-wins, so leaving stale entries here would hide a newly
    /// converted workspace MCP / skill from the next build.
    pub async fn invalidate(&self) {
        let mut guard = self.agent.lock().await;
        if let Some(agent) = guard.take() {
            if !self.bus.is_deleted() {
                let _ = self.store.save_messages(&self.meta.id, &agent.state().messages);
            }
        }
        drop(guard);
        *self.managed_mcp.write().await = Vec::new();
        *self.managed_skills.write().await = Vec::new();
    }

    pub async fn cancel(&self) {
        // Cooperative abort first: take + abort + persist the cached Agent,
        // releasing the agent map lock before we force-abort the task below.
        // Aborting the task while still holding that lock could deadlock: the
        // aborted future's teardown (invalidate / RunGuard) re-acquires it.
        {
            let mut guard = self.agent.lock().await;
            if let Some(agent) = guard.take() {
                agent.abort();
                let _ = self.store.save_messages(&self.meta.id, &agent.state().messages);
            }
        }
        // Then force-abort the prompt task as a last resort. Cooperative abort
        // only lands at tool / model turn boundaries, so a run stuck inside a
        // long shell command or slow MCP request would otherwise keep `running`
        // true forever and replay as still running after every refresh.
        self.abort_run_task().await;
        self.cancel_requested.store(true, Ordering::SeqCst);
        self.approvals.reject_all();
        self.questions.reject_all();
        self.bus.emit("cancelled", json!({ "text": "用户中断了本次运行" }));
    }

    /// Entry point for the spawned prompt task (see `post_prompt`). `post_prompt`
    /// passes its own `JoinHandle` so `cancel()` can force-abort this task even
    /// when cooperative cancellation is not enough.
    pub async fn run_prompt(
        self: &Arc<Self>,
        text: String,
        images: Vec<PromptImage>,
        cfg: AppConfig,
    ) -> Result<()> {
        if self.running.swap(true, Ordering::SeqCst) {
            bail!("该会话正在运行中，请先等待或点击中断");
        }
        self.cancel_requested.store(false, Ordering::SeqCst);
        *self.config_override.lock().await = Some(cfg);
        // RAII: whatever way `do_run` exits — normal return, early bail, a
        // panic, or the task being force-aborted by `cancel()` — the run state
        // is cleared and the stored handle dropped. Without this, an aborted or
        // panicking task would leave `running` stuck true and the UI would
        // replay the session as still running after every refresh.
        let _guard = RunGuard(self.clone());
        self.do_run(text, images).await
    }

    /// Store the spawned prompt task's own handle so `cancel()` can force-abort
    /// it when cooperative cancellation is not enough.
    pub async fn set_run_handle(&self, handle: tokio::task::JoinHandle<()>) {
        if let Ok(mut slot) = self.run_handle.lock() {
            *slot = Some(handle);
        }
    }

    /// Force-abort the in-flight prompt task, if any. Returns whether a task
    /// was actually running. Called by `cancel()` so a run stuck inside a long
    /// tool call / MCP request cannot keep `running` true forever.
    pub async fn abort_run_task(&self) -> bool {
        if let Ok(guard) = self.run_handle.lock() {
            if let Some(handle) = guard.as_ref() {
                handle.abort();
                return true;
            }
        }
        false
    }

    /// Config for the current run: the identity-specific snapshot when one was
    /// supplied, otherwise the shared global projection.
    async fn effective_cfg(&self) -> AppConfig {
        let guard = self.config_override.lock().await;
        if let Some(cfg) = guard.as_ref() {
            return cfg.clone();
        }
        drop(guard);
        self.config.read().await.clone()
    }

    /// Recall unexpired memories whose keywords match the current prompt, from
    /// both the global store (all workspaces) and this workspace's store.
    /// Returns `None` when nothing matches, else the reminder text plus the
    /// matched titles (for a visible `memory_recalled` timeline event).
    fn recall_memory_hint(&self, text: &str) -> Option<(String, Vec<String>)> {
        let mut found = Vec::new();
        if let Ok(rows) = self.global.search_global_memory(text, 8) {
            found.extend(rows);
        }
        if let Ok(rows) = self.store.search_workspace_memory(text, 8) {
            found.extend(rows);
        }
        if found.is_empty() {
            return None;
        }
        found.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        found.truncate(5);
        let titles = found.iter().map(|m| m.title.clone()).collect::<Vec<_>>();
        let mut hint = String::from(
            "以下是与本次任务相关的历史记忆（可复用的经验/坑），请参考并避免重蹈覆辙：",
        );
        for m in &found {
            hint.push_str(&format!(
                "\n- [{}] {}：{}",
                if m.kind == "experience" { "经验" } else { "坑" },
                m.title,
                m.content
            ));
        }
        Some((hint, titles))
    }

    async fn do_run(self: &Arc<Self>, text: String, images: Vec<PromptImage>) -> Result<()> {
        let mut cfg = self.effective_cfg().await;
        self.first_event_deadline_ms.store(0, Ordering::SeqCst);
        if cfg.provider == "faux" {
            self.script.set_responses(demo_steps(&text));
        }

        // A text-only model cannot see images: warn once and drop them before the
        // model is called (the provider would silently ignore them anyway).
        let mut dropped_images = 0usize;
        let images: Vec<PromptImage> = if !images.is_empty() && !cfg.supports_vision {
            dropped_images = images.len();
            Vec::new()
        } else {
            images
        };
        if dropped_images > 0 {
            self.bus.emit(
                "status",
                json!({
                    "state": "running",
                    "text": format!(
                        "当前模型「{}」不支持图片输入，已忽略 {dropped_images} 张图片，继续按文字处理",
                        cfg.model_id
                    ),
                }),
            );
        }

        // `finish_reason=length` is the one stop reason that leaves work
        // unfinished without an error. Instead of stranding the user at
        // "运行结束", compact the history at that point and give the model one
        // more turn with a larger output budget. Bounded to a single extra turn
        // so a model that always burns its budget cannot loop forever; faux and
        // compaction-off runs keep the old behaviour.
        const MAX_LENGTH_CONTINUES: usize = 1;
        let mut attempt = 0usize;
        let mut ended_with_length: bool;

        loop {
            ended_with_length = false;
            // Compact before the Agent is built/cached: the compacted transcript
            // is written back to the store, so `get_agent()` rebuilds from it.
            // Faux scripts have no meaningful history pressure.
            if attempt == 0 && cfg.compaction_enabled && cfg.provider != "faux" {
                match self.maybe_compact(&cfg, false).await {
                    Ok(Some(report)) => {
                        self.bus.emit(
                            "status",
                            json!({
                                "state": "running",
                                "text": format!(
                                    "上下文已压缩（{}）：{} 条历史被折叠/掩码（约 {} → {} tokens）{}",
                                    compaction_strategy_label(report.strategy),
                                    report.compacted,
                                    report.before_tokens,
                                    report.after_tokens,
                                    handoff_hint(report.handoff_id.as_deref()),
                                )
                            }),
                        );
                        // Structured record so the context-stats page can parse it
                        // without relying on the human-readable `status` text.
                        self.bus.emit(
                            "compaction",
                            json!({
                                "compacted": report.compacted,
                                "before_tokens": report.before_tokens,
                                "after_tokens": report.after_tokens,
                                "strategy": report.strategy,
                                "handoff_id": report.handoff_id,
                            }),
                        );
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!("context compaction failed: {err:#}");
                        self.bus.emit(
                            "status",
                            json!({
                                "state": "running",
                                "text": format!("上下文压缩失败，本次按完整历史运行：{err}")
                            }),
                        );
                    }
                }
            }

            // Agent construction may include MCP handshakes (up to a minute);
            // give the UI feedback before that wait instead of looking hung.
            self.bus.emit(
                "status",
                json!({
                    "state": "running",
                    "text": if attempt == 0 {
                        "准备 Agent 与工具中…".to_string()
                    } else {
                        format!("已压缩上下文，正在继续未完成的任务（本次输出预算 {} tokens）", cfg.max_tokens)
                    },
                }),
            );
            let agent = self.get_agent().await?;
            // The lock is released during capability loading, so cancel() can land
            // before the Agent is cached. Abort and reset instead of starting a
            // prompt the user already interrupted.
            if self.cancel_requested.load(Ordering::SeqCst) {
                agent.abort();
                if !self.bus.is_deleted() {
                    let messages = agent.state().messages;
                    self.store.save_messages(&self.meta.id, &messages)?;
                    self.bus.emit("status", json!({ "state": "idle", "text": "已中断" }));
                }
                return Ok(());
            }
            let mut rx = agent.subscribe(); // must subscribe BEFORE prompt()
            let continuation = "上一条回复因输出长度限制（max_tokens）被截断，请继续完成未完成的部分；不要重复已输出的内容。";
            let shown_text = if attempt == 0 {
                text.clone()
            } else {
                continuation.to_string()
            };
            // Announce image attachments on the user bubble so the transcript can
            // render thumbnails; the raw base64 never goes through the event log.
            self.bus.emit(
                "user_message",
                json!({
                    "text": shown_text,
                    "image_count": if attempt == 0 { images.len() } else { 0 },
                    "provider": cfg.provider,
                    "model": if cfg.provider == "faux" { "faux-script" } else { &cfg.model_id },
                }),
            );
            let connect_secs = cfg.connect_timeout_secs;
            let connect_timeout = Duration::from_secs(connect_secs);
            self.bus.emit("status", json!({
                "state": "running",
                "text": format!(
                    "连接模型中（{connect_secs}s 超时 · 限流重试 {} 次 / {}s）",
                    cfg.retry_max_attempts, cfg.retry_interval_secs
                )
            }));

            let runner = agent.clone();
            let mut msgs = Vec::new();
            if attempt == 0 {
                // Memory recall: when enabled, look up unexpired memories whose
                // keywords match this prompt and inject them as a leading context
                // reminder. This runs per-prompt (not baked into the cached system
                // prompt) so a new question can trigger a different memory on the
                // same session.
                if cfg.memory_enabled {
                    if let Some((hint, titles)) = self.recall_memory_hint(&text) {
                        // Visible timeline event so the user sees which past memories
                        // were triggered by this prompt.
                        self.bus.emit(
                            "memory_recalled",
                            json!({
                                "count": titles.len(),
                                "titles": titles,
                            }),
                        );
                        msgs.push(AgentMessage::User(UserMessage::new(
                            UserContent::Text(hint),
                            now_ms(),
                        )));
                    }
                }
                msgs.push(build_user_message(text.clone(), &images));
            } else {
                // The continuation is grounded by the compacted checkpoint (or the
                // retained tail), so it needs no memory reminder or images.
                msgs.push(AgentMessage::User(UserMessage::new(
                    UserContent::Text(continuation.to_string()),
                    now_ms(),
                )));
            }
            let mut handle = Box::pin(tokio::spawn(async move {
                runner.prompt_messages(msgs).await
            }));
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
                        // A configured backoff between retries is expected silence,
                        // not a hung endpoint. `first_event_deadline_ms` already
                        // includes a full connect window for the newest attempt.
                        let absolute = self.first_event_deadline_ms.load(Ordering::SeqCst);
                        let now = now_ms().max(0) as u64;
                        if absolute > now {
                            deadline = tokio::time::Instant::now() + Duration::from_millis(absolute - now);
                            continue;
                        }
                        self.cancel_requested.store(true, Ordering::SeqCst);
                        agent.abort();
                        self.approvals.reject_all();
                        self.questions.reject_all();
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
                                // Detect an output-budget truncation before the event
                                // is mapped so the end note can say we are continuing.
                                let mut current_tokens: u64 = 0;
                                if let AgentEvent::AgentEnd { messages } = &ev {
                                    ended_with_length = messages
                                        .iter()
                                        .rev()
                                        .find_map(|m| match m {
                                            AgentMessage::Assistant(a) => {
                                                Some(a.stop_reason == StopReason::Length)
                                            }
                                            _ => None,
                                        })
                                        .unwrap_or(false);
                                    current_tokens =
                                        messages.iter().map(estimate_message_tokens).sum();
                                }
                                // The continuation only pays off when there is
                                // history worth folding: if the transcript is
                                // still inside the retained tail, compaction
                                // would be a no-op and the note must not promise
                                // it. Same floor `maybe_compact` uses when
                                // continuing from a length truncation.
                                let retain_floor =
                                    (MODEL_CONTEXT_WINDOW as f64 * cfg.compaction_retain_ratio)
                                        as u64;
                                let will_continue = ended_with_length
                                    && attempt < MAX_LENGTH_CONTINUES
                                    && cfg.compaction_enabled
                                    && cfg.provider != "faux"
                                    && current_tokens > retain_floor
                                    && !self.cancel_requested.load(Ordering::SeqCst)
                                    && !self.bus.is_deleted();
                                let persist_now = transcript_landed(&ev)
                                    && !self.cancel_requested.load(Ordering::SeqCst)
                                    && !self.bus.is_deleted();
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
                                    map_agent_event(&self.bus, &self.timings, ev, will_continue);
                                }
                                if persist_now {
                                    // Flush as soon as a message settles. The agent
                                    // loop can be killed mid-tool (Stop-Process /
                                    // service restart); the old tail-only save
                                    // lost the entire transcript in that case.
                                    let messages = agent.state().messages;
                                    if let Err(err) = self.store.save_messages(&self.meta.id, &messages) {
                                        tracing::warn!(
                                            "incremental transcript save failed for {}: {err:#}",
                                            self.meta.id
                                        );
                                    }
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
            }

            if ended_with_length
                && attempt < MAX_LENGTH_CONTINUES
                && cfg.compaction_enabled
                && cfg.provider != "faux"
                && !self.cancel_requested.load(Ordering::SeqCst)
                && !self.bus.is_deleted()
            {
                // Compaction is the point of the continuation: the truncated
                // turn stays in the retained tail (or inside the checkpoint),
                // so the model resumes from a smaller, still-coherent history.
                // Snapshot managed capabilities before invalidate() clears them:
                // this is a continuation of the same run, not a fresh prompt.
                let mcp_snapshot = self.managed_mcp.read().await.clone();
                let skills_snapshot = self.managed_skills.read().await.clone();
                // lower_threshold=true: the continuation's whole point is to
                // shrink history so the retry fits the output budget. Gate on
                // "anything worth folding" (the retained tail), not the 80 %
                // window-pressure threshold, which a max_tokens truncation
                // almost never reaches — that mismatch left the end note
                // promising a compaction that never ran.
                match self.maybe_compact(&cfg, true).await {
                    Ok(Some(report)) => {
                        self.bus.emit(
                            "status",
                            json!({
                                "state": "running",
                                "text": format!(
                                    "输出被 max_tokens 截断，已压缩历史（{}，{} 条，约 {} → {} tokens）{}，正在继续任务",
                                    compaction_strategy_label(report.strategy),
                                    report.compacted,
                                    report.before_tokens,
                                    report.after_tokens,
                                    handoff_hint(report.handoff_id.as_deref()),
                                )
                            }),
                        );
                        self.bus.emit(
                            "compaction",
                            json!({
                                "compacted": report.compacted,
                                "before_tokens": report.before_tokens,
                                "after_tokens": report.after_tokens,
                                "strategy": report.strategy,
                                "handoff_id": report.handoff_id,
                            }),
                        );
                    }
                    Ok(None) => {
                        self.bus.emit(
                            "status",
                            json!({
                                "state": "running",
                                "text": "输出被 max_tokens 截断，历史未达压缩阈值，按当前上下文继续"
                            }),
                        );
                    }
                    Err(err) => {
                        tracing::warn!("compaction after length truncation failed: {err:#}");
                        self.bus.emit(
                            "status",
                            json!({
                                "state": "running",
                                "text": format!("输出被 max_tokens 截断，压缩失败，按当前上下文继续：{err}")
                            }),
                        );
                    }
                }
                // The same small budget would truncate the continuation too.
                // The bump is per-run only: `config_override` is replaced by the
                // next `run_prompt`, so settings are never silently changed.
                cfg.max_tokens = clamp_max_tokens(cfg.max_tokens.saturating_mul(2));
                *self.config_override.lock().await = Some(cfg.clone());
                // Rebuild from the compacted transcript with the new budget.
                self.invalidate().await;
                self.set_managed_capabilities(mcp_snapshot, skills_snapshot).await;
                self.first_event_deadline_ms.store(0, Ordering::SeqCst);
                attempt += 1;
                continue;
            }

            if !self.bus.is_deleted() {
                self.bus.emit("status", json!({ "state": "idle", "text": "空闲" }));
                // Post-run memory summary: run in the background so it never blocks
                // returning to idle. It reuses a silent agent (no event persist /
                // broadcast) and only stores a memory when the model reports one.
                if self.cfg_memory_enabled_now().await {
                    let this = self.clone();
                    tokio::spawn(async move {
                        if let Err(err) = this.auto_save_memory_summary().await {
                            tracing::debug!("memory summary skipped: {err:#}");
                        }
                    });
                }
            }
            break;
        }
        Ok(())
    }

    /// Quick check of the master memory switch without a full config load.
    async fn cfg_memory_enabled_now(&self) -> bool {
        self.effective_cfg().await.memory_enabled
    }

    /// After a task completes, ask a silent agent whether this run produced a
    /// reusable experience or pitfall worth persisting, and let it call
    /// `memory_save` if so. Runs on a silent bus (no event persistence or
    /// broadcast) so the user never sees a second agent turn in the transcript.
    ///
    /// Failures are non-fatal: the summarizer is best-effort and must never
    /// block or corrupt the main run's completion.
    async fn auto_save_memory_summary(&self) -> Result<()> {
        // The user cancelled or the session was deleted: do not record.
        if self.cancel_requested.load(Ordering::SeqCst) || self.bus.is_deleted() {
            return Ok(());
        }
        let messages = self.store.read_messages(&self.meta.id)?;
        // Walk the transcript to find the last real user request and the final
        // assistant reply, skipping the injected memory-recall reminder.
        let mut last_user = String::new();
        let mut last_assistant = String::new();
        for m in &messages {
            match m {
                AgentMessage::User(u) => {
                    if let Some(text) = u.content.as_text() {
                        let t = text.trim();
                        // Ignore the leading memory-recall reminder we injected.
                        if t.starts_with("以下是与本次任务相关的历史记忆") {
                            continue;
                        }
                        if !t.is_empty() {
                            last_user = t.to_string();
                        }
                    }
                }
                AgentMessage::Assistant(a) => {
                    let mut text = String::new();
                    for block in &a.content {
                        if let rpi_ai::types::Content::Text(t) = block {
                            text.push_str(&t.text);
                        }
                    }
                    let t = text.trim();
                    if !t.is_empty() {
                        last_assistant = t.to_string();
                    }
                }
                _ => {}
            }
        }
        if last_assistant.trim().is_empty() {
            return Ok(()); // nothing to summarise
        }
        // Bound the context we feed the summarizer so a long task does not
        // balloon the summarization call.
        let user_brief: String = last_user.chars().take(800).collect();
        let reply_brief: String = last_assistant.chars().take(4000).collect();
        let prompt = format!(
            "任务已结束，请做一次收尾记忆判断。\n\n本次用户请求：\n{user_brief}\n\n你的最终回复：\n{reply_brief}\n\n\
             判断本次是否产生了值得跨任务复用的经验或坑（例如：某个命令/API 在 Windows 上会失败、某个项目约定、某个工具的正确用法、某个需要避免的陷阱）。\
             如果有，调用 memory_save 保存（scope 用默认 workspace，kind 用 pitfall 或 experience，设置能反映主题的 keywords，若该知识会随时间过时则设 expires_in_days）；\
             如果没有值得保存的，不要调用任何工具，直接回复“无”。只做判断，不要执行其他操作。"
        );

        // Build a dedicated silent agent (empty history) so its transcript and
        // events stay out of the visible session. memory_save is data-only and
        // needs no approval, so the summarizer can persist without a prompt.
        // Snapshot the existing workspace-memory ids so we can detect what the
        // summarizer added and surface it as a visible `memory_saved` event.
        let before_ids: std::collections::HashSet<String> = self
            .store
            .list_workspace_memory()
            .map(|v| v.into_iter().map(|m| m.id).collect())
            .unwrap_or_default();
        let silent_bus: SharedBus = Arc::new(EventBus::open_silent(&self.meta.id));
        let agent = self.build_agent_on(silent_bus, Vec::new()).await?;
        let prompt_msg = AgentMessage::User(UserMessage::new(
            UserContent::Text(prompt),
            now_ms(),
        ));
        // Bound the whole summarization so a slow model cannot hang the session
        // teardown (it runs detached, but still hold a sane ceiling).
        let _ = tokio::time::timeout(
            Duration::from_secs(120),
            agent.prompt_messages(vec![prompt_msg]),
        )
        .await;
        // Emit a visible timeline event for any memory the summarizer saved, so
        // the user sees the memory was recorded (not just silently persisted).
        if let Ok(after) = self.store.list_workspace_memory() {
            let added: Vec<_> = after
                .into_iter()
                .filter(|m| !before_ids.contains(&m.id))
                .map(|m| {
                    json!({
                        "id": m.id,
                        "title": m.title,
                        "kind": m.kind,
                        "content": m.content,
                    })
                })
                .collect();
            if !added.is_empty() {
                self.bus.emit("memory_saved", json!({ "saved": added }));
            }
        }
        Ok(())
    }

    async fn get_agent(&self) -> Result<Arc<Agent>> {
        if let Some(agent) = self.agent.lock().await.as_ref() {
            return Ok(agent.clone());
        }
        // Agent construction now includes MCP handshakes that can take up to a
        // minute. Never hold the cache lock across that await: cancel() and
        // invalidate() must stay responsive while capabilities connect.
        let agent = self.build_agent().await?;
        let mut guard = self.agent.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        *guard = Some(agent.clone());
        Ok(agent)
    }

    async fn build_agent(&self) -> Result<Arc<Agent>> {
        let messages = self.store.read_messages(&self.meta.id).unwrap_or_default();
        self.build_agent_on(self.bus.clone(), messages).await
    }

    /// Build an agent on a specific event bus. `build_agent()` uses the
    /// session's real bus and its persisted transcript; the post-run memory
    /// summary passes a silent bus and a compact context so its events never
    /// persist or reach the visible session stream.
    async fn build_agent_on(
        &self,
        bus: SharedBus,
        messages: Vec<AgentMessage>,
    ) -> Result<Arc<Agent>> {
        let cfg = self.effective_cfg().await;
        // Tools always run in the workspace this session belongs to, even when
        // the globally active workspace points somewhere else.
        let workspace = self.workspace_path.clone();

        let (provider, model): (Arc<dyn Provider>, Model) = if cfg.provider == "faux" {
            let provider: Arc<dyn Provider> = FauxProvider::new(self.script.clone());
            let model = provider.models()[0].clone();
            (provider, model)
        } else {
            build_openai_provider(&cfg)?
        };

        let runtime = ToolRuntime {
            bus: bus.clone(),
            approvals: self.approvals.clone(),
            workspace,
            auto_approve: self.auto_approve.clone(),
        };
        // `.agents` is re-scanned on every Agent build. MCP handshakes are
        // time-boxed so a dead server can never stall the first prompt.
        let managed_mcp = self.managed_mcp.read().await.clone();
        let managed_skills = self.managed_skills.read().await.clone();
        let caps = crate::capabilities::load(
            &runtime.workspace,
            &runtime,
            Duration::from_secs(cfg.connect_timeout_secs.max(60)),
            &managed_mcp,
            &managed_skills,
        )
        .await;
        let mut tools = build_tools(&runtime);
        // Built-in interaction tools (task list + ask user) are always present,
        // independent of `.agents` discovery. They are local/data-only and need
        // no approval gate, so they are not wrapped.
        tools.push(Arc::new(crate::interaction::TodoTool::new(bus.clone())));
        tools.push(Arc::new(crate::interaction::AskUserTool::new(
            bus.clone(),
            self.questions.clone(),
        )));
        // Memory tools: let the agent persist/recall reusable experiences and
        // pitfalls. Always present (the master switch is checked at recall time
        // in `do_run`); they are data-only, so no approval gate is needed.
        if cfg.memory_enabled {
            let mt = crate::agent::memory::MemoryTools {
                global: self.global.clone(),
                workspace: self.store.clone(),
                session_id: self.meta.id.clone(),
                embedding: cfg.embedding.clone(),
                proxy_url: cfg.proxy_url.clone(),
                https_proxy: cfg.https_proxy.clone(),
                bus: bus.clone(),
            };
            tools.extend(crate::agent::memory::build_memory_tools(mt));
        }
        tools.extend(caps.extra_tools);
        // Sub-agent delegation (see `agent/subagent.rs`): the agent can hand an
        // independent sub-task to a child agent. The child runs in its own
        // session (replayable) and its approval requests are forwarded here, so
        // the user approves them in the parent session. A silent bus means a
        // background run (the memory summarizer) — never delegate from there.
        let subagent_section = if cfg.subagent_enabled && !bus.is_silent() {
            let defs = crate::agent::subagent::discover(&runtime.workspace);
            let host = Arc::new(crate::agent::subagent::SubagentHost {
                parent_session_id: self.meta.id.clone(),
                workspace_id: self.meta.workspace_id.clone(),
                workspace: runtime.workspace.clone(),
                store: self.store.clone(),
                global: self.global.clone(),
                approvals: self.approvals.clone(),
                timings: self.timings.clone(),
                parent_bus: bus.clone(),
                cfg: cfg.clone(),
                auto_approve: self.auto_approve.clone(),
                depth: 0,
            });
            tools.push(Arc::new(crate::agent::subagent::SubagentTool::new(host)));
            crate::agent::subagent::prompt_section(&defs)
        } else {
            String::new()
        };
        bus.emit("agents_loaded", caps.event);

        // Fixed per-build context overhead: the composed system prompt and the
        // serialized tool definitions actually sent to the model. Emitted as a
        // persisted event so the context panel can report these two cost centres
        // from the log (a replayed session reconstructs them) without re-running
        // `.agents` discovery or an MCP handshake at read time.
        let composed_prompt = format!(
            "{}\n\n{}\n{}\n{}{}",
            cfg.system_prompt,
            BASELINE_SYSTEM_PROMPT,
            shell_kind().hint(),
            caps.system_prompt,
            subagent_section
        );
        let tool_defs: Vec<Value> = tools
            .iter()
            .map(|tool| serde_json::to_value(tool.schema()).unwrap_or(Value::Null))
            .collect();
        bus.emit(
            "context_fixed",
            json!({
                "system_prompt_bytes": composed_prompt.len(),
                "tool_defs": tool_defs,
            }),
        );

        let agent = AgentBuilder::new()
            .model(model)
            .system_prompt(composed_prompt)
            .tools(tools)
            .messages(messages)
            .stream_fn(make_stream_fn(
                provider,
                Duration::from_secs(cfg.stream_idle_timeout_secs),
                RetryPolicy {
                    max_attempts: cfg.retry_max_attempts,
                    interval: Duration::from_secs(cfg.retry_interval_secs),
                    connect_timeout_secs: cfg.connect_timeout_secs,
                },
                bus.clone(),
                self.first_event_deadline_ms.clone(),
            ))
            .session_id(self.meta.id.clone())
            .build()
            .map_err(|e| anyhow!("build rpi agent failed: {e:?}"))?;
        Ok(Arc::new(agent))
    }

    /// Estimate context pressure against the model window and, past the
    /// configured threshold, shrink the transcript. Layers, in order:
    ///   A. observation masking (local) — bulky tool payloads become previews;
    ///   0. summary checkpoint (one model call) — only when it actually pays;
    ///   C. hard truncation (local) — anchor + recent tail, middle dropped;
    ///   E. handoff (local) — transcript replaced by a record in `workspace.sqlite`.
    /// Returns `Ok(None)` when nothing needed compacting; the compacted
    /// transcript is persisted so the next `build_agent()` picks it up.
    async fn maybe_compact(
        &self,
        cfg: &AppConfig,
        lower_threshold: bool,
    ) -> Result<Option<CompactionReport>> {
        let messages = self.store.read_messages(&self.meta.id)?;
        let before_tokens: u64 = messages.iter().map(estimate_message_tokens).sum();
        // Two entry points share this fn:
        // - pre-prompt (lower_threshold=false): the transcript must actually be
        //   pressing the context window before it is worth a summarizer call.
        // - length-continuation (lower_threshold=true): max_tokens truncation
        //   says nothing about context pressure, so the normal 80 % gate almost
        //   never opens. The continuation's goal is to shrink history so the
        //   retry fits; compress whenever there is anything worth folding (the
        //   transcript exceeds the retained tail).
        let ratio = if lower_threshold {
            cfg.compaction_retain_ratio
        } else {
            cfg.compaction_threshold_ratio
        };
        let threshold = (MODEL_CONTEXT_WINDOW as f64 * ratio) as u64;
        if before_tokens <= threshold {
            return Ok(None);
        }
        // Escalating to a handoff is only justified by real window pressure,
        // never by the lowered continuation gate.
        let window_threshold = (MODEL_CONTEXT_WINDOW as f64 * cfg.compaction_threshold_ratio) as u64;
        let retain_tokens = (MODEL_CONTEXT_WINDOW as f64 * cfg.compaction_retain_ratio) as u64;
        self.bus.emit(
            "status",
            json!({
                "state": "running",
                "text": format!(
                    "上下文接近模型窗口上限（约 {before_tokens} / {} tokens），正在压缩历史…",
                    MODEL_CONTEXT_WINDOW
                )
            }),
        );

        // Layer A: mask first. It is free, cannot fail, and shrinks both the
        // region the summarizer has to read and the tail it would keep.
        let (mut working, masked_count) = mask_observations(&messages);
        let mut strategy = CompactionStrategy::Mask;
        let mut compacted = masked_count;
        let mut handoff_id: Option<String> = None;

        // Layer 0: the summary checkpoint, only when there is a foldable region
        // and the summarizer has not just failed twice in a row.
        let mut summary_used = false;
        let failures = self.compaction_failures.load(Ordering::SeqCst);
        if let Some(keep_from) = select_keep_from(&working, retain_tokens) {
            if failures < MAX_CONSECUTIVE_COMPACTION_FAILURES {
                match build_openai_provider(cfg) {
                    Ok((provider, model)) => {
                        match summarize_region(
                            provider,
                            model,
                            &working[..keep_from],
                            cfg,
                            || self.cancel_requested.load(Ordering::SeqCst),
                        )
                        .await
                        {
                            Ok(summary) => {
                                let mut candidate =
                                    Vec::with_capacity(working.len() - keep_from + 1);
                                candidate.push(AgentMessage::User(UserMessage::new(
                                    UserContent::Text(frame_summary(&summary)),
                                    now_ms(),
                                )));
                                candidate.extend_from_slice(&working[keep_from..]);
                                let candidate_tokens: u64 =
                                    candidate.iter().map(estimate_message_tokens).sum();
                                let working_tokens: u64 =
                                    working.iter().map(estimate_message_tokens).sum();
                                if (candidate_tokens as f64)
                                    <= working_tokens as f64 * (1.0 - MIN_SUMMARY_GAIN)
                                {
                                    working = candidate;
                                    strategy = CompactionStrategy::Summary;
                                    compacted = keep_from;
                                    summary_used = true;
                                    self.compaction_failures.store(0, Ordering::SeqCst);
                                } else {
                                    tracing::warn!(
                                        "compaction summary did not pay off ({working_tokens} → {candidate_tokens} tokens); using local fallback"
                                    );
                                }
                            }
                            Err(err) => {
                                if !self.cancel_requested.load(Ordering::SeqCst) {
                                    self.compaction_failures.fetch_add(1, Ordering::SeqCst);
                                }
                                tracing::warn!(
                                    "compaction summarizer failed, using local fallback: {err:#}"
                                );
                            }
                        }
                    }
                    Err(err) => {
                        self.compaction_failures.fetch_add(1, Ordering::SeqCst);
                        tracing::warn!("compaction provider unavailable: {err:#}");
                    }
                }
            }
        }

        // Layer C: hard truncation whenever the summary path did not run or did
        // not pay off.
        if !summary_used {
            if let Some(truncated) = hard_truncate(&working) {
                compacted = compacted.max(working.len() - truncated.len());
                working = truncated;
                strategy = CompactionStrategy::Truncate;
            }
        }

        let mut after_tokens: u64 = working.iter().map(estimate_message_tokens).sum();

        // Layer E: nothing local helped (or a single message alone blows the
        // window). Externalise the session into `workspace.sqlite` and restart
        // from the handoff record.
        if after_tokens >= before_tokens || after_tokens > window_threshold {
            let reason = if after_tokens >= before_tokens {
                "local compaction could not shrink the transcript"
            } else {
                "transcript still above the window threshold after local compaction"
            };
            let content = build_handoff_content(&messages, before_tokens, reason);
            let files = collect_touched_files(&messages);
            let record = self
                .store
                .save_handoff(&self.meta.id, reason, &content, &files, before_tokens)?;
            working = vec![AgentMessage::User(UserMessage::new(
                UserContent::Text(format!(
                    "{HANDOFF_PREAMBLE}\n\n<session-handoff id=\"{}\">\n{content}\n</session-handoff>",
                    record.id
                )),
                now_ms(),
            ))];
            after_tokens = working.iter().map(estimate_message_tokens).sum();
            compacted = messages.len();
            strategy = CompactionStrategy::Handoff;
            handoff_id = Some(record.id);
        }

        // Drop the cached Agent first: its `invalidate()` save would overwrite
        // the compacted rows with the full transcript. After the drop, the
        // explicit save wins and the next build reads the checkpoint.
        self.invalidate().await;
        self.store.save_messages(&self.meta.id, &working)?;
        Ok(Some(CompactionReport {
            compacted,
            before_tokens,
            after_tokens,
            strategy: strategy.as_str(),
            handoff_id,
        }))
    }
}

/// Which layer produced the compacted transcript.
#[derive(Clone, Copy)]
enum CompactionStrategy {
    /// Observation masking only (local).
    Mask,
    /// Model-written summary checkpoint over the folded region.
    Summary,
    /// Hard truncation: anchor + recent tail (local).
    Truncate,
    /// Transcript replaced by a `workspace.sqlite` handoff record (local).
    Handoff,
}

impl CompactionStrategy {
    fn as_str(self) -> &'static str {
        match self {
            CompactionStrategy::Mask => "mask",
            CompactionStrategy::Summary => "summary",
            CompactionStrategy::Truncate => "truncate",
            CompactionStrategy::Handoff => "handoff",
        }
    }
}

/// Short Chinese label for a strategy tag, for the status line.
fn compaction_strategy_label(strategy: &str) -> &'static str {
    match strategy {
        "mask" => "工具输出掩码",
        "summary" => "摘要合并",
        "truncate" => "硬截断",
        "handoff" => "交接记录",
        _ => "压缩",
    }
}

/// Extra status text when the transcript was replaced by a handoff record.
fn handoff_hint(handoff_id: Option<&str>) -> String {
    match handoff_id {
        Some(id) => format!(
            "；历史已无法继续压缩，已写入交接记录 {id}（workspace.sqlite 的 handoff 表），建议开启新会话继续"
        ),
        None => String::new(),
    }
}

/// Result of a successful compaction, for the status line.
struct CompactionReport {
    /// Number of leading messages folded into the summary.
    compacted: usize,
    before_tokens: u64,
    after_tokens: u64,
    /// Which layer produced the result: mask / summary / truncate / handoff.
    strategy: &'static str,
    /// Set when the transcript was replaced by a handoff record.
    handoff_id: Option<String>,
}

/// Build the non-faux provider used both by `build_agent` and by the
/// compaction summarizer (same endpoint, same credentials).
pub(crate) fn build_openai_provider(cfg: &AppConfig) -> Result<(Arc<dyn Provider>, Model)> {
    let mut model = Model::new(
        cfg.model_id.clone(),
        cfg.model_id.clone(),
        Api::OpenaiCompletions,
        "openai-compatible",
        cfg.base_url.clone(),
    );
    model.context_window = MODEL_CONTEXT_WINDOW;
    // Per-request output budget (visible answer + hidden reasoning). Reasoning
    // models draw from this while thinking, so a small value ends the run early
    // with `finish_reason=length` and no answer. Admin-configurable.
    model.max_tokens = u64::from(cfg.max_tokens);
    // A reasoning model streams chain-of-thought in a dedicated field. Without
    // this config rpi-ai still *parses* `reasoning_content` deltas, but it will
    // not echo them back on later turns — a truncated thinking-only turn then
    // gets dropped and the model re-emits its reasoning as plain prose in the
    // answer (the "thinking leaked out of the card" symptom). Enabling the
    // DeepSeek compat keeps reasoning on its own channel across the whole run.
    if cfg.reasoning {
        model.reasoning = true;
        model.compat = Some(StreamingProtocolCompat::OpenaiCompletions(
            OpenaiCompletionsCompat {
                thinking_format: Some(OpenaiThinkingFormat::Deepseek),
                requires_reasoning_content: Some(true),
                reasoning_counts_toward_max_tokens: Some(true),
                // DeepSeek controls thinking via `thinking`, not the OpenAI
                // `reasoning_effort` field — do not emit the latter.
                supports_reasoning_effort: Some(false),
                // The endpoint bills reasoning inside `max_tokens`; keep the
                // plain field name and let rpi-ai reserve headroom on top.
                max_tokens_field: Some(MaxTokensField::MaxTokens),
                ..Default::default()
            },
        ));
    }
    // Only advertise image input when the model profile says it supports vision.
    // The OpenAI-compatible provider drops image blocks entirely when `Image` is
    // absent from `model.input`, so a text-only model silently ignores them.
    if cfg.supports_vision {
        model.input.push(InputModality::Image);
    }
    // reqwest's per-request `timeout` covers the whole streamed body,
    // so it cannot be shortened without truncating long replies.
    // `connect_timeout` bounds the TCP/TLS handshake instead; the
    // session watchdog bounds the wait for the first model event.
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs));
    // Route through a user-configured HTTP(S) proxy. `proxy_url` covers both
    // http and https targets; `https_proxy` overrides the HTTPS leg only.
    // reqwest's `no_proxy`/env handling stays default when both are empty.
    let http_proxy = cfg
        .proxy_url
        .trim()
        .to_string();
    let https_proxy = if cfg.https_proxy.trim().is_empty() {
        http_proxy.clone()
    } else {
        cfg.https_proxy.trim().to_string()
    };
    if !https_proxy.is_empty() {
        let proxy = reqwest::Proxy::all(&https_proxy)?;
        builder = builder.proxy(proxy);
    } else if !http_proxy.is_empty() {
        builder = builder.proxy(reqwest::Proxy::http(&http_proxy)?);
        builder = builder.proxy(reqwest::Proxy::https(&http_proxy)?);
    }
    let client = builder.build()?;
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
    Ok((Arc::new(provider) as Arc<dyn Provider>, model))
}

#[derive(Clone, Copy)]
pub(crate) struct RetryPolicy {
    /// Extra attempts after the first overload-style failure; `0` disables it.
    pub(crate) max_attempts: u32,
    pub(crate) interval: Duration,
    pub(crate) connect_timeout_secs: u64,
}

/// How a provider terminal `Error` must be handled.
enum ModelErrorKind {
    /// 429 / 408 / 409 / 5xx, or an explicit rate-limit / overload message.
    Overloaded,
    /// The stream went silent between events for longer than
    /// `stream_idle_timeout`. For reasoning models this is usually a long
    /// think, not a network fault, so it gets its own actionable message.
    IdleTimeout,
    /// DNS / TCP / TLS / connect failures: the endpoint is unreachable.
    /// The user wants an immediate stop here, not a retry storm.
    Network,
    /// Auth, bad request, aborted, SSE corruption, etc.
    Other,
}

/// Bridge rpi-ai's async `Provider::stream_simple` to rpi-agent's synchronous
/// `StreamFn` contract: return a fresh consumer immediately and forward events
/// from a spawned task.
///
/// This bridge also owns retries. `rpi-ai`'s built-in retry uses a hard-coded
/// exponential backoff and treats transport errors as retryable, which does not
/// match the product rule (network down -> stop, overload -> configurable
/// fixed-interval retry). The library retry is therefore disabled and terminal
/// `Error` events are intercepted here **before** being pushed: the producer
/// closes itself on the first terminal event, so a retryable error must never
/// reach it.
///
/// `opts.signal` is the agent's abort token, so `Session`'s connect watchdog /
/// user cancel can interrupt both the in-flight HTTP request and the backoff.
pub(crate) fn make_stream_fn(
    provider: Arc<dyn Provider>,
    stream_idle_timeout: Duration,
    retry: RetryPolicy,
    bus: SharedBus,
    deadline_ms: Arc<AtomicU64>,
) -> StreamFn {
    stream_fn(
        move |model: &Model, ctx: &AiContext, opts: &SimpleStreamOptions| {
            let (mut producer, stream) = create_assistant_message_event_stream();
            let provider = provider.clone();
            let model = model.clone();
            let ctx = ctx.clone();
            let mut opts = opts.clone();
            opts.stream_idle_timeout = Some(stream_idle_timeout);
            opts.max_retries = Some(0);
            // Turn on the thinking channel for reasoning models. Without it the
            // DeepSeek compat above would send `thinking: {"type":"disabled"}`
            // and reasoning would fall back into plain content.
            if model.reasoning {
                opts.reasoning = Some(ThinkingLevel::Medium);
            }
            let signal = opts.signal.clone();
            let bus = bus.clone();
            let deadline_ms = deadline_ms.clone();
            tokio::spawn(async move {
                let mut attempt = 0u32;
                loop {
                    let mut source = provider.stream_simple(&model, &ctx, &opts).await;
                    let mut failed: Option<AssistantMessageEvent> = None;
                    let mut produced_any = false;
                    while let Some(event) = source.next().await {
                        let done = matches!(event, AssistantMessageEvent::Done { .. });
                        if matches!(event, AssistantMessageEvent::Error { .. }) {
                            // Keep the terminal event aside: pushing it would
                            // close the producer and make a retry impossible.
                            failed = Some(event);
                            break;
                        }
                        if !producer.push(event).await {
                            return;
                        }
                        produced_any = true;
                        if done {
                            return;
                        }
                    }
                    let Some(error_event) = failed else {
                        return; // consumer closed / cancelled without a terminal
                    };
                    let detail = match &error_event {
                        AssistantMessageEvent::Error { error, .. } => {
                            error.error_message.clone().unwrap_or_default()
                        }
                        _ => String::new(),
                    };
                    let kind = classify_model_error(&detail);
                    let brief: String = detail.chars().take(160).collect();
                    // Only retry before any byte of a reply reached the client;
                    // otherwise a retry would duplicate half a message.
                    let can_retry = matches!(&kind, ModelErrorKind::Overloaded)
                        && !produced_any
                        && attempt < retry.max_attempts;
                    if !can_retry {
                        let note = match (&kind, attempt) {
                            (ModelErrorKind::IdleTimeout, _) => Some(
                                "模型流式响应静默超时（两个事件之间长时间无数据，常见于思考过久）。已停止本次运行。可在设置中调大「流式静默超时」，或换用思考更快的模型。\n原始错误："
                                    .to_string(),
                            ),
                            (ModelErrorKind::Network, _) => Some(
                                "网络或连接失败，按策略不重试，已停止。请检查 Base URL / 网络 / 代理。\n原始错误："
                                    .to_string(),
                            ),
                            (ModelErrorKind::Overloaded, n) if n > 0 => Some(format!(
                                "已按配置重试 {n} 次仍被限流或服务繁忙，已停止。可在设置中调整「重试次数 / 重试间隔」。\n原始错误："
                            )),
                            (ModelErrorKind::Overloaded, _) => Some(
                                "模型限流或服务繁忙，当前未启用重试（重试次数为 0），已停止。\n原始错误："
                                    .to_string(),
                            ),
                            _ => None,
                        };
                        let _ = producer
                            .push(annotate_error(error_event, note.as_deref()))
                            .await;
                        return;
                    }

                    attempt += 1;
                    let secs = retry.interval.as_secs();
                    // A configured backoff is expected silence: move the
                    // absolute deadline to (backoff + a full connect window)
                    // from now. It is deliberately NOT cleared after the sleep,
                    // otherwise the watchdog would fall back to the original
                    // deadline and kill a later attempt that is still healthy.
                    deadline_ms.store(
                        now_ms().max(0) as u64
                            + retry.interval.as_millis() as u64
                            + retry.connect_timeout_secs * 1_000,
                        Ordering::SeqCst,
                    );
                    bus.emit(
                        "status",
                        json!({
                            "state": "retry",
                            "text": format!(
                                "模型限流/繁忙，{secs}s 后重试 {}/{}：{brief}",
                                attempt, retry.max_attempts
                            )
                        }),
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(retry.interval) => {}
                        _ = signal.cancelled() => {
                            let _ = producer.push(error_event).await;
                            return;
                        }
                    }
                    bus.emit(
                        "status",
                        json!({
                            "state": "running",
                            "text": format!(
                                "第 {attempt} 次重试连接中（{}s 超时）",
                                retry.connect_timeout_secs
                            )
                        }),
                    );
                }
            });
            stream
        },
    )
}

/// `AiError`'s Display renders HTTP failures as `http error <code>: <body>`;
/// transport failures have no code (`http error: <reqwest detail>`).
fn http_status_from_error(text: &str) -> Option<u16> {
    let rest = text.strip_prefix("http error ")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn classify_model_error(message: &str) -> ModelErrorKind {
    let lower = message.to_ascii_lowercase();
    // Must be checked before the generic Network keywords: the idle-watchdog
    // message contains "timeout" but is not a connect/DNS/TLS failure.
    if lower.contains("stream idle timeout") || lower.contains("stream-idle-timeout") {
        return ModelErrorKind::IdleTimeout;
    }
    if let Some(status) = http_status_from_error(&lower) {
        return if matches!(status, 408 | 409 | 429) || status >= 500 {
            ModelErrorKind::Overloaded
        } else {
            ModelErrorKind::Other
        };
    }
    const OVERLOAD: &[&str] = &[
        "429",
        "rate limit",
        "rate_limit",
        "ratelimit",
        "too many requests",
        "overloaded",
        "capacity",
        "quota",
        "throttl",
        "server busy",
        "service busy",
        "try again later",
        "503",
        "502",
    ];
    if OVERLOAD.iter().any(|key| lower.contains(key)) {
        return ModelErrorKind::Overloaded;
    }
    const NETWORK: &[&str] = &[
        "http error:",
        "timed out",
        "timeout",
        "connection",
        "connect",
        "dns",
        "tls",
        "socket",
        "unreachable",
        "network",
        "eof",
        "reset by peer",
        "failed to lookup",
    ];
    if NETWORK.iter().any(|key| lower.contains(key)) {
        return ModelErrorKind::Network;
    }
    ModelErrorKind::Other
}

fn annotate_error(
    event: AssistantMessageEvent,
    note: Option<&str>,
) -> AssistantMessageEvent {
    match (event, note) {
        (AssistantMessageEvent::Error { reason, mut error }, Some(prefix)) => {
            let detail = error.error_message.take().unwrap_or_default();
            error.error_message = Some(format!("{prefix}{detail}"));
            AssistantMessageEvent::Error { reason, error }
        }
        (other, _) => other,
    }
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

/// Events that mean the transcript has grown (or settled) and should be
/// flushed to SQLite immediately. Streaming deltas are deliberately excluded:
/// they don't change `AgentState::messages`, and re-saving on each one would
/// just rewrite an unchanged snapshot.
fn transcript_landed(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::MessageEnd { .. }
            | AgentEvent::ToolExecutionEnd { .. }
            | AgentEvent::TurnEnd { .. }
            | AgentEvent::AgentEnd { .. }
    )
}

/// Build the user `AgentMessage` sent to the model. Plain text stays a simple
/// string (cheaper, and identical to the pre-image behaviour); any attached
/// images promote the content to a block list so the provider serialises them.
fn build_user_message(text: String, images: &[PromptImage]) -> AgentMessage {
    if images.is_empty() {
        return AgentMessage::User(UserMessage::new(UserContent::Text(text), now_ms()));
    }
    let mut blocks = Vec::with_capacity(images.len() + 1);
    if !text.trim().is_empty() {
        blocks.push(Content::text(text));
    }
    for image in images {
        blocks.push(Content::Image(ImageContent {
            kind: ImageContentType,
            data: image.data.clone().into(),
            mime_type: image.mime_type.clone(),
        }));
    }
    AgentMessage::User(UserMessage::new(UserContent::Blocks(blocks), now_ms()))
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
/// `length_will_continue` changes the `length` end note from "run over" to
/// "compacting and continuing" so the transcript does not contradict itself.
pub(crate) fn map_agent_event(
    bus: &SharedBus,
    timings: &ToolTimings,
    event: AgentEvent,
    length_will_continue: bool,
) {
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
        } => match *assistant_message_event {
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
            // A reasoning model that exhausts its output budget on thinking
            // ends the run with `stop_reason: length` and no answer / tool
            // call, which otherwise looks like a clean finish. Call it out.
            if let AgentMessage::Assistant(a) = &message {
                if a.stop_reason == StopReason::Length {
                    bus.emit(
                        "status",
                        json!({
                            "state": "running",
                            "text": "输出已达 max_tokens 上限（思考挤占了输出预算），本次回答被截断。可在设置中调大「最大输出 tokens」。"
                        }),
                    );
                }
            }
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
            // rpi-agent ends the loop on `Stop` AND on `Error` / `Aborted` /
            // `Length` / `Deferred`. A silent end leaves a blank assistant
            // bubble plus "空闲", which reads like an unexplained interruption.
            // Persist why the run stopped in this WireEvent so both the live UI
            // and a replay after refresh can explain it.
            let last_assistant = messages.iter().rev().find_map(|m| match m {
                AgentMessage::Assistant(a) => Some(a.as_ref()),
                _ => None,
            });
            let tool_failures = messages
                .iter()
                .filter(|m| matches!(m, AgentMessage::ToolResult(t) if t.is_error))
                .count();
            let error_message = last_assistant
                .and_then(|a| a.error_message.clone())
                .unwrap_or_default();
            let empty_reply = last_assistant
                .map(|a| Content::text_only(&a.content, "\n").trim().is_empty())
                .unwrap_or(true);
            let reason = match last_assistant.map(|a| a.stop_reason) {
                Some(StopReason::Error) => {
                    let detail: String = error_message.chars().take(200).collect();
                    if detail.is_empty() {
                        "模型返回错误，运行已停止（详见上方错误）".to_string()
                    } else {
                        format!("模型返回错误，运行已停止：{detail}")
                    }
                }
                Some(StopReason::Aborted) => {
                    "模型标记本次运行为已中止（aborted），已停止".to_string()
                }
                Some(StopReason::Length) => {
                    if length_will_continue {
                        "输出达到 max_tokens 上限，回答被截断；正在压缩上下文并继续本次任务".to_string()
                    } else {
                        "输出达到 max_tokens 上限，回答被截断（可在设置中调大「最大输出 tokens」）".to_string()
                    }
                }
                Some(StopReason::Deferred) => {
                    "模型请求延后处理（deferred），本次运行已停止".to_string()
                }
                Some(StopReason::Pending) => {
                    "模型响应未完成时连接结束，本次运行已停止".to_string()
                }
                _ if tool_failures > 0 && empty_reply => format!(
                    "模型没有给出回复就结束了本次运行，有 {tool_failures} 个工具失败（详见上方失败卡片）；任务可能未完成"
                ),
                _ if empty_reply => {
                    "模型未返回任何文本就结束了本次运行（没有可显示的内容）".to_string()
                }
                _ => String::new(), // a normal, answered completion needs no note
            };
            bus.emit(
                "agent_end",
                json!({
                    "message_count": messages.len(),
                    "stop_reason": last_assistant.map(|a| a.stop_reason.as_str()).unwrap_or("unknown"),
                    "reason": reason,
                    "tool_failures": tool_failures,
                }),
            );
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

// ---------------------------------------------------------------------------
// Context compaction (dsh compaction-basic port)
//
// Trigger: estimated transcript tokens exceed `context_window * threshold`.
// Selection: keep a recent verbatim tail worth `context_window * retain`
// tokens; the boundary never splits an assistant tool-call / tool-result pair.
// Replacement: the compacted span is condensed by one auxiliary model call
// into a structured checkpoint, framed as a single user message that replaces
// the whole span in the persisted transcript.
// ---------------------------------------------------------------------------

/// Tags wrapping the structured summary inside the replacement user message.
const SUMMARY_OPEN_TAG: &str = "<compacted-summary>";
const SUMMARY_CLOSE_TAG: &str = "</compacted-summary>";

/// Delivered as the FINAL user message after the replayed region rather than a
/// system prompt, mirroring dsh: the compaction call shares its prefix with the
/// conversation so provider caches stay warm.
const COMPACTION_INSTRUCTION: &str = r##"You are now acting as a compaction engine for this AI coding assistant. Condense the conversation ABOVE into a structured checkpoint that lets another model resume the work with no loss of essential context.

Output EXACTLY the Markdown structure below: keep every section, in order. Use terse bullets, not prose paragraphs. Write "(none)" for an empty section — never drop a section.

## Primary Request and Intent
- [the user's original and evolving goals; quote verbatim where the exact wording matters]

## Key Technical Concepts
- [technologies, frameworks, patterns, and conventions in play]

## Files and Code
- [exact path: why it matters, key changes or snippets]

## Errors and Fixes
- [error: how it was resolved, plus any related user feedback]

## Pending Jobs
- [explicitly requested work not yet completed]

## Current Work
- [precisely what was in progress at this checkpoint]

## Next Step
- [the single next action, directly in line with the most recent request, or "(none)"]

## Critical Context
- [decisions and their rationale, constraints, user preferences, open questions, data needed to continue]

Rules:
- Write concise English engineering prose. Preserve exact file paths, commands, error strings, identifiers, numeric values, function signatures, and syntax fragments.
- Capture user feedback and explicit instructions faithfully, especially corrections.
- Do NOT mention this summarization request or that the context was compacted.
- Output only the checkpoint text: do not call any tool or take any other action.
- If the conversation already contains a <compacted-summary> block, it is a PRIOR checkpoint. Do not copy it forward verbatim: preserve still-true facts, drop stale ones, and merge newer information into a single consolidated summary under the same structure."##;

/// Framing that makes the replacement user message read as established context.
const CHECKPOINT_PREAMBLE: &str = "This is an automatically generated checkpoint condensing an earlier span of the conversation to free up context. Treat the captured context as established background and build on it without restating it. Continue the task directly from the messages that follow, without acknowledging this checkpoint.";

/// Rough token estimate: UTF-8 bytes / 3. Over-counts ASCII (≈4 bytes per
/// token) which is the safe direction — compacting a little early is fine,
/// compacting too late means an overflowing request. Images are flat-priced
/// because base64 length says nothing about vision tokens.
fn estimate_message_tokens(message: &AgentMessage) -> u64 {
    let text_len = match message {
        AgentMessage::User(user) => match &user.content {
            UserContent::Text(text) => text.len(),
            UserContent::Blocks(blocks) => Content::text_only(blocks, "\n").len(),
        },
        AgentMessage::Assistant(a) => a
            .content
            .iter()
            .map(|c| match c {
                Content::Text(t) => t.text.len(),
                Content::Thinking(t) => t.thinking.len(),
                Content::ToolCall(call) => call.arguments.to_string().len(),
                Content::Image(_) => 4_096,
            })
            .sum(),
        AgentMessage::ToolResult(result) => Content::text_only(&result.content, "\n").len(),
        AgentMessage::Custom(custom) => Content::text_only(&custom.content, "\n").len(),
    };
    (text_len as u64 / 3).max(1)
}

/// Index of the first message kept verbatim (`messages[keep_from..]`), or None
/// when there is nothing worth compacting. Walks back from the tail until the
/// retained window holds at least `retain_tokens`, then moves the boundary
/// forward past tool results so a compacted assistant tool call is never
/// separated from its result.
fn select_keep_from(messages: &[AgentMessage], retain_tokens: u64) -> Option<usize> {
    if messages.is_empty() {
        return None;
    }
    let mut accumulated = 0u64;
    let mut keep_from = messages.len();
    for (idx, message) in messages.iter().enumerate().rev() {
        accumulated += estimate_message_tokens(message);
        keep_from = idx;
        if accumulated >= retain_tokens {
            break;
        }
    }
    // A boundary resting on a tool result means its tool call would sit in the
    // compacted region and the request would be rejected; pull the pair into
    // the tail instead. Backing off to 0 means nothing can be compacted.
    while keep_from > 0 && matches!(messages[keep_from], AgentMessage::ToolResult(_)) {
        keep_from -= 1;
    }
    if keep_from == 0 {
        return None;
    }
    Some(keep_from)
}

/// `AgentMessage` → provider-facing `Message`; custom app messages drop out,
/// same as the agent loop's default converter.
fn to_ai_message(message: &AgentMessage) -> Option<AiMessage> {
    match message {
        AgentMessage::User(user) => Some(AiMessage::User(user.clone())),
        AgentMessage::Assistant(a) => Some(AiMessage::Assistant(a.clone())),
        AgentMessage::ToolResult(t) => Some(AiMessage::ToolResult(t.clone())),
        AgentMessage::Custom(_) => None,
    }
}

/// Run one auxiliary summarization call over the compacted region. The region's
/// messages are replayed verbatim with the compaction instruction appended as
/// the final user message. Fails on a model error or the overall deadline;
/// callers are expected to degrade to "no compaction this round".
async fn summarize_region(
    provider: Arc<dyn Provider>,
    model: Model,
    region: &[AgentMessage],
    cfg: &AppConfig,
    cancelled: impl Fn() -> bool,
) -> Result<String> {
    let mut converted: Vec<AiMessage> = region.iter().filter_map(to_ai_message).collect();
    // The region's last assistant may carry tool calls whose results never
    // arrived (an interrupted turn tail). A dangling tool call without its
    // result is rejected by providers, so strip the call blocks and keep the
    // prose; if nothing is left, drop the message.
    if let Some(AiMessage::Assistant(last)) = converted.last_mut() {
        if last.content.iter().any(|c| matches!(c, Content::ToolCall(_))) {
            last.content
                .retain(|c| !matches!(c, Content::ToolCall(_)));
            if last.content.is_empty() {
                converted.pop();
            }
        }
    }
    converted.push(AiMessage::User(UserMessage::new(
        UserContent::Text(COMPACTION_INSTRUCTION.to_string()),
        now_ms(),
    )));
    let ctx = AiContext::new(converted);
    let mut opts = SimpleStreamOptions::default();
    opts.api_key = if cfg.api_key.is_empty() {
        None
    } else {
        Some(cfg.api_key.clone())
    };
    opts.timeout = Some(Duration::from_secs(180));
    opts.stream_idle_timeout = Some(Duration::from_secs(cfg.stream_idle_timeout_secs.max(30)));
    // A failed compaction must not drag on: no retries, one bounded attempt.
    opts.max_retries = Some(0);
    opts.max_tokens = Some(4096);

    let mut source = provider.stream_simple(&model, &ctx, &opts).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    let mut summary = String::new();
    loop {
        let event = tokio::time::timeout_at(deadline, source.next())
            .await
            .map_err(|_| anyhow!("摘要请求超时（180s）"))?;
        let Some(event) = event else {
            break;
        };
        if cancelled() {
            anyhow::bail!("压缩已取消");
        }
        match event {
            AssistantMessageEvent::TextDelta { delta, .. } => summary.push_str(&delta),
            AssistantMessageEvent::Error { error, .. } => {
                let detail = error
                    .error_message
                    .unwrap_or_else(|| "模型返回错误".into());
                anyhow::bail!(
                    "摘要模型返回错误：{}",
                    detail.chars().take(160).collect::<String>()
                );
            }
            AssistantMessageEvent::Done { .. } => break,
            _ => {}
        }
    }
    let summary = summary.trim().to_string();
    if summary.is_empty() {
        anyhow::bail!("摘要为空");
    }
    Ok(summary)
}

/// Wrap the raw summary in the durable checkpoint framing.
fn frame_summary(summary: &str) -> String {
    format!("{CHECKPOINT_PREAMBLE}\n\n{SUMMARY_OPEN_TAG}\n{summary}\n{SUMMARY_CLOSE_TAG}")
}

// ---------------------------------------------------------------------------
// Compaction fallbacks (observation masking → hard truncation → handoff)
//
// Summarization is the nice path, but it is a model call: it can fail, time
// out, or simply not pay for itself when the foldable region is small. The
// three layers below are local and deterministic, so a compaction round always
// ends with a smaller transcript instead of "nothing happened this round".
// ---------------------------------------------------------------------------

/// Blocks longer than this (in chars) are candidates for masking.
const MASK_TEXT_THRESHOLD_CHARS: usize = 1_500;
/// Preview kept at the head / tail of a masked block.
const MASK_HEAD_CHARS: usize = 400;
const MASK_TAIL_CHARS: usize = 200;

/// Messages kept verbatim by the hard truncation, before tool-pair backoff.
const HARD_KEEP_RECENT_MESSAGES: usize = 6;
/// Cap for the "original request" anchor re-inserted by the hard truncation.
const HARD_ANCHOR_CHARS: usize = 2_000;
/// A summary must shrink the transcript by at least this fraction, otherwise it
/// is treated as not worth its cost and the local fallback takes over.
const MIN_SUMMARY_GAIN: f64 = 0.15;
/// After this many consecutive summarizer failures the model call is skipped
/// entirely and only the local layers run.
const MAX_CONSECUTIVE_COMPACTION_FAILURES: u64 = 2;

/// Head/tail preview of `text` with an explicit "N chars masked" marker in the
/// middle. Char-based so multi-byte content never splits a code point.
fn clip_middle(text: &str, head: usize, tail: usize, label: &str) -> String {
    let total = text.chars().count();
    if total <= head + tail {
        return text.to_string();
    }
    let head_s: String = text.chars().take(head).collect();
    let tail_s: String = text.chars().skip(total - tail).collect();
    format!(
        "{head_s}\n… [{label}: {} chars masked] …\n{tail_s}",
        total - head - tail
    )
}

/// Mask every oversized block in place. Returns whether anything changed.
fn mask_blocks(blocks: &mut Vec<Content>, label: &str) -> bool {
    let mut changed = false;
    for block in blocks.iter_mut() {
        match block {
            Content::Text(t) => {
                if t.text.chars().count() > MASK_TEXT_THRESHOLD_CHARS {
                    t.text = clip_middle(&t.text, MASK_HEAD_CHARS, MASK_TAIL_CHARS, label);
                    changed = true;
                }
            }
            Content::Thinking(t) => {
                if t.thinking.chars().count() > MASK_TEXT_THRESHOLD_CHARS {
                    t.thinking = clip_middle(&t.thinking, MASK_HEAD_CHARS, MASK_TAIL_CHARS, label);
                    changed = true;
                }
            }
            Content::ToolCall(call) => {
                let rendered = call.arguments.to_string();
                if rendered.chars().count() > MASK_TEXT_THRESHOLD_CHARS {
                    let preview: String = rendered.chars().take(MASK_HEAD_CHARS).collect();
                    call.arguments = json!({
                        "_masked": format!(
                            "{preview} … [tool arguments: {} chars masked]",
                            rendered.chars().count() - MASK_HEAD_CHARS
                        )
                    });
                    changed = true;
                }
            }
            Content::Image(_) => {}
        }
    }
    changed
}

/// Layer A — observation masking. Bulky tool results, tool arguments and
/// reasoning blocks are replaced by a head/tail preview plus a size marker.
/// Purely local: no model call, cannot fail, and tool-call/result pairing is
/// untouched because ids and message order are preserved.
fn mask_observations(messages: &[AgentMessage]) -> (Vec<AgentMessage>, usize) {
    let mut changed = 0usize;
    let out: Vec<AgentMessage> = messages
        .iter()
        .map(|message| {
            let mut message = message.clone();
            let hit = match &mut message {
                AgentMessage::ToolResult(result) => {
                    let label = format!("tool output {}", result.tool_name);
                    mask_blocks(&mut result.content, &label)
                }
                AgentMessage::Assistant(assistant) => {
                    mask_blocks(&mut assistant.content, "assistant block")
                }
                AgentMessage::User(_) | AgentMessage::Custom(_) => false,
            };
            if hit {
                changed += 1;
            }
            message
        })
        .collect();
    (out, changed)
}

/// Flattened text of a user message.
fn user_text(user: &UserMessage) -> String {
    match &user.content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(blocks) => Content::text_only(blocks, "\n"),
    }
}

/// File paths referenced by tool calls in `messages` (deduplicated, capped).
fn collect_touched_files(messages: &[AgentMessage]) -> Vec<String> {
    const PATH_KEYS: [&str; 5] = ["path", "file_path", "filePath", "file", "target_file"];
    let mut files: Vec<String> = Vec::new();
    for message in messages {
        let AgentMessage::Assistant(assistant) = message else {
            continue;
        };
        for block in &assistant.content {
            let Content::ToolCall(call) = block else {
                continue;
            };
            let Some(args) = call.arguments.as_object() else {
                continue;
            };
            for key in PATH_KEYS {
                if let Some(value) = args.get(key).and_then(|v| v.as_str()) {
                    let value = value.trim();
                    if !value.is_empty() && !files.iter().any(|f| f == value) && files.len() < 40 {
                        files.push(value.to_string());
                    }
                }
            }
        }
    }
    files
}

/// Local stand-in for the summary: a one-message note describing what the hard
/// truncation dropped (counts, tools used, files touched).
fn dropped_region_note(dropped: &[AgentMessage]) -> String {
    let mut tool_names: Vec<String> = Vec::new();
    let mut assistant_count = 0usize;
    for message in dropped {
        if let AgentMessage::Assistant(assistant) = message {
            assistant_count += 1;
            for block in &assistant.content {
                if let Content::ToolCall(call) = block {
                    if !tool_names.iter().any(|n| n == &call.name) && tool_names.len() < 20 {
                        tool_names.push(call.name.clone());
                    }
                }
            }
        }
    }
    let files = collect_touched_files(dropped);
    let mut note = format!(
        "[history truncated] {} earlier messages ({} assistant turns) were dropped to free context. \
         Their tool outputs are no longer available; re-read any file you still need.",
        dropped.len(),
        assistant_count
    );
    if !tool_names.is_empty() {
        note.push_str(&format!("\nTools used earlier: {}.", tool_names.join(", ")));
    }
    if !files.is_empty() {
        note.push_str(&format!("\nFiles touched earlier: {}.", files.join(", ")));
    }
    note
}

/// Layer C — hard truncation. Keeps the original-request anchor, a note about
/// the dropped span and the most recent messages verbatim; the boundary never
/// splits an assistant tool call from its result. Returns `None` when there is
/// nothing droppable (the tail already covers the transcript).
fn hard_truncate(messages: &[AgentMessage]) -> Option<Vec<AgentMessage>> {
    if messages.len() <= HARD_KEEP_RECENT_MESSAGES + 1 {
        return None;
    }
    let mut keep_from = messages.len() - HARD_KEEP_RECENT_MESSAGES;
    while keep_from > 0 && matches!(messages[keep_from], AgentMessage::ToolResult(_)) {
        keep_from -= 1;
    }
    if keep_from == 0 {
        return None;
    }
    let dropped = &messages[..keep_from];
    let mut out: Vec<AgentMessage> = Vec::with_capacity(messages.len() - keep_from + 2);
    // Anchor: the first user message is the original task, the one thing the
    // model must never lose.
    if let Some(first_user) = dropped.iter().find_map(|m| match m {
        AgentMessage::User(user) => Some(user),
        _ => None,
    }) {
        let anchor: String = user_text(first_user).chars().take(HARD_ANCHOR_CHARS).collect();
        out.push(AgentMessage::User(UserMessage::new(
            UserContent::Text(format!("[original request]\n{anchor}")),
            now_ms(),
        )));
    }
    out.push(AgentMessage::User(UserMessage::new(
        UserContent::Text(dropped_region_note(dropped)),
        now_ms(),
    )));
    out.extend_from_slice(&messages[keep_from..]);
    Some(out)
}

/// Layer E — build the handoff document stored in `workspace.sqlite`.
fn build_handoff_content(messages: &[AgentMessage], before_tokens: u64, reason: &str) -> String {
    let first_user = messages
        .iter()
        .find_map(|m| match m {
            AgentMessage::User(user) => Some(user_text(user)),
            _ => None,
        })
        .unwrap_or_default();
    let last_user = messages
        .iter()
        .rev()
        .find_map(|m| match m {
            AgentMessage::User(user) => Some(user_text(user)),
            _ => None,
        })
        .unwrap_or_default();
    let files = collect_touched_files(messages);
    let recent_assistant: Vec<String> = messages
        .iter()
        .rev()
        .filter_map(|m| match m {
            AgentMessage::Assistant(a) => Some(
                a.content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text(t) if !t.text.trim().is_empty() => Some(t.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .filter(|text| !text.trim().is_empty())
        .take(3)
        .map(|text| text.chars().take(600).collect::<String>())
        .collect();

    let clip = |text: &str, max: usize| -> String { text.chars().take(max).collect() };
    let mut doc = String::new();
    doc.push_str("# Session handoff\n\n");
    doc.push_str(&format!("- Reason: {reason}\n"));
    doc.push_str(&format!("- Transcript size before handoff: ~{before_tokens} tokens\n"));
    doc.push_str(&format!("- Messages in the abandoned transcript: {}\n\n", messages.len()));
    doc.push_str("## Original request\n\n");
    doc.push_str(&clip(&first_user, 2_000));
    doc.push_str("\n\n## Most recent user message\n\n");
    doc.push_str(&clip(&last_user, 2_000));
    doc.push_str("\n\n## Files touched\n\n");
    if files.is_empty() {
        doc.push_str("(none detected)\n");
    } else {
        for file in &files {
            doc.push_str(&format!("- {file}\n"));
        }
    }
    doc.push_str("\n## Latest assistant notes (newest first)\n\n");
    if recent_assistant.is_empty() {
        doc.push_str("(none)\n");
    } else {
        for note in &recent_assistant {
            doc.push_str(&format!("- {}\n", note.replace('\n', " ")));
        }
    }
    doc.push_str("\n## How to resume\n\n");
    doc.push_str(
        "Re-read the files listed above to rebuild working context, then continue from the most \
         recent user message. The earlier transcript is not available in this session.\n",
    );
    doc
}

/// Framing for the single message that replaces an abandoned transcript.
const HANDOFF_PREAMBLE: &str = "This session's transcript could not be shrunk further and has been replaced by a durable handoff record stored in the workspace database. Treat it as established background, re-read any file you still need, and continue the task directly without acknowledging the handoff.";


#[cfg(test)]
mod compaction_fallback_tests {
    use super::*;
    use rpi_ai::types::{ToolResultMessage, ToolResultRole};

    fn user(text: &str) -> AgentMessage {
        AgentMessage::User(UserMessage::new(UserContent::Text(text.to_string()), 0))
    }

    fn tool_result(id: &str, name: &str, text: &str) -> AgentMessage {
        AgentMessage::ToolResult(Box::new(ToolResultMessage {
            role: ToolResultRole,
            tool_call_id: id.to_string(),
            tool_name: name.to_string(),
            content: vec![Content::text(text)],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            is_error: false,
            timestamp: 0,
        }))
    }

    #[test]
    fn clip_middle_keeps_head_tail_and_reports_size() {
        let text = "a".repeat(5_000);
        let clipped = clip_middle(&text, 400, 200, "tool output read");
        assert!(clipped.starts_with(&"a".repeat(400)));
        assert!(clipped.ends_with(&"a".repeat(200)));
        assert!(clipped.contains("4400 chars masked"));
        // Short text is returned untouched.
        assert_eq!(clip_middle("short", 400, 200, "x"), "short");
    }

    #[test]
    fn mask_observations_shrinks_only_oversized_blocks() {
        let big = tool_result("c1", "read_file", &"x".repeat(20_000));
        let small = tool_result("c2", "read_file", "tiny");
        let (masked, changed) = mask_observations(&[big, small]);
        assert_eq!(changed, 1);
        let before: u64 = [tool_result("c1", "read_file", &"x".repeat(20_000))]
            .iter()
            .map(estimate_message_tokens)
            .sum();
        let after: u64 = masked.iter().map(estimate_message_tokens).sum();
        assert!(after < before / 4, "masking must cut the payload: {before} → {after}");
        // Pairing metadata survives masking.
        let AgentMessage::ToolResult(r) = &masked[0] else {
            panic!("expected tool result");
        };
        assert_eq!(r.tool_call_id, "c1");
        assert_eq!(r.tool_name, "read_file");
    }

    #[test]
    fn hard_truncate_keeps_anchor_and_recent_tail() {
        let mut messages = vec![user("original task")];
        for i in 0..20 {
            messages.push(user(&format!("filler {i}")));
        }
        messages.push(user("latest question"));
        let out = hard_truncate(&messages).expect("something droppable");
        assert!(out.len() < messages.len());
        let first = user_text(match &out[0] {
            AgentMessage::User(u) => u,
            _ => panic!("anchor must be a user message"),
        });
        assert!(first.contains("original task"));
        let last = user_text(match &out[out.len() - 1] {
            AgentMessage::User(u) => u,
            _ => panic!("tail must end with the latest user message"),
        });
        assert_eq!(last, "latest question");
    }

    #[test]
    fn hard_truncate_never_starts_the_tail_on_a_tool_result() {
        // The naive boundary (len - HARD_KEEP_RECENT_MESSAGES) lands on a tool
        // result; the pair must be pulled into the tail instead.
        let mut messages = vec![user("original task")];
        for i in 0..5 {
            messages.push(user(&format!("filler {i}")));
        }
        messages.push(tool_result("c9", "shell", "output"));
        for i in 0..5 {
            messages.push(user(&format!("tail {i}")));
        }
        assert!(matches!(
            messages[messages.len() - HARD_KEEP_RECENT_MESSAGES],
            AgentMessage::ToolResult(_)
        ));
        let out = hard_truncate(&messages).expect("something droppable");
        // out = [original-request anchor, dropped-region note] + tail
        assert!(
            !matches!(out[2], AgentMessage::ToolResult(_)),
            "tail must not begin with an orphaned tool result"
        );
        assert!(
            out.iter()
                .any(|m| matches!(m, AgentMessage::ToolResult(_))),
            "the tool result must be retained together with its call"
        );
    }

    #[test]
    fn hard_truncate_returns_none_when_nothing_is_droppable() {
        let messages: Vec<AgentMessage> = (0..3).map(|i| user(&format!("m{i}"))).collect();
        assert!(hard_truncate(&messages).is_none());
    }
}
