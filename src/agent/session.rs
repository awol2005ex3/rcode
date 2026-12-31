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
    InputModality, Model, Provider, SimpleStreamOptions, StreamingProtocolCompat,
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
use crate::agent::compaction::{
    self as compaction, CompactionReport, strategy_label as compaction_strategy_label,
    handoff_hint,
};
use crate::store::{GlobalDb, WorkspaceDb};
use crate::tools::{ToolRuntime, build_tools, shell_kind};

pub type SharedConfig = Arc<AsyncRwLock<AppConfig>>;
pub type SharedFlag = Arc<AtomicBool>;

/// Hard-coded capacity of the openai-compatible model (`build_agent`). Shared
/// with the compaction trigger, which measures against the same window.
pub const MODEL_CONTEXT_WINDOW: u64 = 128_000;

/// Capacity the compaction triggers measure against. The model profile has no
/// per-model window yet, so every profile uses the hard-coded capacity above;
/// this indirection exists so a per-model value can land here without touching
/// the compaction layers.
pub(crate) fn resolve_model_context_window(_cfg: &AppConfig) -> u64 {
    MODEL_CONTEXT_WINDOW
}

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
    /// Process-wide model call throttle. Shared with every model call path
    /// (sub-agents, compaction summaries, git drafts) so the per-model limits
    /// hold across sessions; `None` only for isolated tests.
    limiter: Option<Arc<crate::agent::ratelimit::RateLimiter>>,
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
    /// Tiered mode: transcript size at the last fold (the nudge cadence
    /// baseline). `0` = no fold yet (first sight).
    compact_baseline_tokens: AtomicU64,
    /// Tiered mode: an offer was made and not answered yet — no repeat until
    /// the transcript grows again.
    compact_offer_pending: AtomicBool,
}

impl Session {
    pub fn new(
        store: Arc<WorkspaceDb>,
        global: Arc<GlobalDb>,
        meta: SessionMeta,
        config: SharedConfig,
        auto_approve: SharedFlag,
        limiter: Arc<crate::agent::ratelimit::RateLimiter>,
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
            limiter: Some(limiter),
            auto_approve,
            script: FauxScript::new(),
            managed_mcp: AsyncRwLock::new(Vec::new()),
            managed_skills: AsyncRwLock::new(Vec::new()),
            compaction_failures: AtomicU64::new(0),
            compact_baseline_tokens: AtomicU64::new(0),
            compact_offer_pending: AtomicBool::new(false),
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
        // Tiered mode: rebuild the view and run the nudge cadence before the
        // Agent is built (the previous turn's tool results have landed by now).
        if let Err(err) = self.prepare_tiered(&self.effective_cfg().await).await {
            tracing::warn!("tiered compaction prepare failed: {err:#}");
        }
        self.do_run(text, images).await
    }

    /// Tiered mode: rebuild the model view and run the nudge cadence BEFORE the
    /// Agent is built. Unloading of oversized tool results happens here too (the
    /// previous turn's results have landed by now). Cheap and idempotent, so it
    /// runs on every prompt; nothing happens below the usage floor.
    async fn prepare_tiered(&self, cfg: &AppConfig) -> Result<()> {
        if !crate::agent::nudge::mode_is_tiered(cfg) || !cfg.compaction_enabled {
            return Ok(());
        }
        self.sync_tiered(cfg, false).await.map(|_| ())
    }

    /// Tiered mode: render the view and decide whether to fold. Returns the
    /// report when a fold ran.
    pub(crate) async fn sync_tiered(
        &self,
        cfg: &AppConfig,
        lower_threshold: bool,
    ) -> Result<Option<CompactionReport>> {
        if !cfg.compaction_enabled {
            return Ok(None);
        }
        // Drop the cached Agent first: it would otherwise keep serving the raw
        // transcript and overwrite the rendered view on its next save.
        self.invalidate().await;
        crate::agent::compaction::tiered_sync(self, cfg, lower_threshold).await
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
                                        messages.iter().map(Session::estimate_message_tokens).sum();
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

    pub(crate) async fn get_agent(&self) -> Result<Arc<Agent>> {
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
    pub(crate) async fn build_agent_on(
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

        // L0 / CCR: unload oversized tool results at arrival (tiered mode only;
        // the silent memory-summary bus keeps its results inline).
        let unload = if cfg.ccr_enabled
            && crate::agent::nudge::mode_is_tiered(&cfg)
            && !bus.is_silent()
        {
            Some(crate::tools::UnloadHook {
                store: self.store.clone(),
                session_id: self.meta.id.clone(),
                min_tokens: cfg.ccr_min_tool_tokens,
                inline_tokens: cfg.ccr_inline_tokens,
                position: Arc::new(AtomicU64::new(0)),
            })
        } else {
            None
        };
        let runtime = ToolRuntime {
            bus: bus.clone(),
            approvals: self.approvals.clone(),
            workspace,
            auto_approve: self.auto_approve.clone(),
            unload,
            proxy_url: cfg.proxy_url.clone(),
            https_proxy: cfg.https_proxy.clone(),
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
        // L0 / CCR: let the model resolve `[unloaded …]` pointers back to the
        // original tool output (tiered mode only; the rows only exist there).
        if cfg.ccr_enabled && crate::agent::nudge::mode_is_tiered(&cfg) && !bus.is_silent() {
            tools.push(Arc::new(crate::agent::unload::RetrieveTool::new(
                &self.store,
                self.meta.id.clone(),
                cfg.ccr_inline_tokens,
            )));
        }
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
        // Session full-text search (see `agent/session_search.rs`): the model can
        // recover what an earlier session decided instead of re-reading the
        // timeline. Data-only read over this session's own workspace DB, so it
        // needs no approval gate.
        tools.push(Arc::new(crate::agent::session_search::SessionSearchTool::new(
            &self.store,
            self.meta.id.clone(),
        )));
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
                limiter: self.shared_limiter(),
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
                    limiter: self.limiter.clone(),
                    limits: self.limits(&cfg),
                },
                bus.clone(),
                self.first_event_deadline_ms.clone(),
            ))
            .session_id(self.meta.id.clone())
            .build()
            .map_err(|e| anyhow!("build rpi agent failed: {e:?}"))?;
        Ok(Arc::new(agent))
    }

    /// Estimate context pressure against the model window and shrink the
    /// transcript when needed. Two implementations share this entry point:
    ///   * `mask_summary` (default) — the dsh-style four layers described on
    ///     `compaction::maybe_compact`;
    ///   * `tiered` — arrival-time unloading + model-driven folding + T1/T2/T3
    ///     blocks (see `agent/compaction.rs`).
    /// Returns `Ok(None)` when nothing needed compacting; the compacted
    /// transcript is persisted so the next `build_agent()` picks it up.
    async fn maybe_compact(
        &self,
        cfg: &AppConfig,
        lower_threshold: bool,
    ) -> Result<Option<CompactionReport>> {
        crate::agent::compaction::maybe_compact(self, cfg, lower_threshold).await
    }

    // ---- accessors used by `agent/compaction.rs` (tiered mode) ----

    /// Token estimate of one message (UTF-8 bytes / 3; images flat-priced).
    pub(crate) fn estimate_message_tokens(message: &AgentMessage) -> u64 {
        compaction::estimate_message_tokens(message)
    }

    pub(crate) fn store(&self) -> &Arc<WorkspaceDb> {
        &self.store
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.meta.id
    }

    /// Throttle of the profile in `cfg` (per-model settings travel with the
    /// model block, so a sub-agent that switches models gets that model's limits).
    pub(crate) fn limits(&self, cfg: &AppConfig) -> crate::protocol::ModelRateLimit {
        crate::agent::ratelimit::limits_for(
            &cfg.base_url,
            &cfg.model_id,
            &cfg.api_key,
            cfg.min_interval_ms,
            cfg.rpm_per_min,
        )
    }

    /// Process-wide limiter shared with every other model call.
    pub(crate) fn limiter(&self) -> Option<&Arc<crate::agent::ratelimit::RateLimiter>> {
        self.limiter.as_ref()
    }

    /// Limiter for children to share; a session without one (isolated tests)
    /// gets a fresh process-local instance so the contract stays the same.
    fn shared_limiter(&self) -> Arc<crate::agent::ratelimit::RateLimiter> {
        self.limiter
            .clone()
            .unwrap_or_else(|| Arc::new(crate::agent::ratelimit::RateLimiter::new()))
    }

    pub(crate) fn compact_baseline(&self) -> Option<u64> {
        match self.compact_baseline_tokens.load(Ordering::SeqCst) {
            0 => None,
            tokens => Some(tokens),
        }
    }

    pub(crate) fn set_compact_baseline(&self, tokens: u64) {
        self.compact_baseline_tokens.store(tokens.max(1), Ordering::SeqCst);
        self.compact_offer_pending.store(false, Ordering::SeqCst);
    }

    pub(crate) fn compact_offer_pending(&self) -> bool {
        self.compact_offer_pending.load(Ordering::SeqCst)
    }

    pub(crate) fn mark_compact_offer_pending(&self) {
        self.compact_offer_pending.store(true, Ordering::SeqCst);
    }

    pub(crate) fn note_compaction_failure(&self) {
        self.compaction_failures.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn note_compaction_success(&self) {
        self.compaction_failures.store(0, Ordering::SeqCst);
    }

    /// Whether the summarizer has failed so often that the model call should be
    /// skipped this round (only the local layers run). A broken endpoint or a
    /// model that rejects the compaction prompt must not cost one doomed call
    /// per prompt.
    pub(crate) fn compaction_model_exhausted(&self) -> bool {
        self.compaction_failures.load(Ordering::SeqCst)
            >= crate::agent::compaction::MAX_CONSECUTIVE_COMPACTION_FAILURES
    }

    pub(crate) fn compaction_cancelled(&self) -> bool {
        self.cancel_requested.load(Ordering::SeqCst)
    }

    // ---- ACP takeover (external agent takes over this session) ----

    /// Hand the current task to an external ACP agent, let it work, then feed
    /// its conclusion back so this session can carry on.
    ///
    /// The takeover runs as its own task rather than inside `do_run`: the
    /// built-in agent is aborted first (invariant: only one writer per
    /// workspace at a time), and the ACP round-trip has its own lifecycle
    /// (child process, permission requests, cancellation).
    ///
    /// Two data paths meet here, and they are deliberately kept apart
    /// (invariant 13):
    ///   * the ACP agent's *process* lands in the `events` table, so the Web UI
    ///     shows it in the same timeline as the built-in agent;
    ///   * the ACP agent's *conclusion* lands in the `messages` table, so the
    ///     built-in agent's next turn actually knows what happened.
    pub async fn acp_takeover(
        self: &Arc<Self>,
        task: String,
        images: Vec<PromptImage>,
        agent: crate::protocol::AcpAgentConfig,
    ) -> Result<()> {
        if self.running.swap(true, Ordering::SeqCst) {
            bail!("该会话正在运行中，请先等待或点击中断");
        }
        let _guard = RunGuard(self.clone());
        self.cancel_requested.store(false, Ordering::SeqCst);

        let result = self.acp_takeover_inner(task, images, agent).await;

        // Whatever happened, the session must not stay "running": the built-in
        // agent may continue afterwards, and the UI must be able to send again.
        if !self.bus.is_deleted() {
            self.bus.emit(
                "status",
                json!({ "state": "idle", "text": "ACP 接管结束" }),
            );
        }
        result
    }

    /// The actual takeover round-trip.
    async fn acp_takeover_inner(
        self: &Arc<Self>,
        task: String,
        images: Vec<PromptImage>,
        agent: crate::protocol::AcpAgentConfig,
    ) -> Result<()> {
        let task = if task.trim().is_empty() {
            self.last_user_request().await
                .ok_or_else(|| anyhow!("ACP 接管需要具体任务：请先描述要交给外部 agent 的任务"))?
        } else {
            task
        };
        // Show the handed-over task in the main transcript and timeline (and on
        // replay), just like a normal user turn — otherwise ACP takeover looks
        // like it silently swallowed the prompt.
        self.bus.emit("user_message", json!({ "text": task, "image_count": images.len() }));

        // Stop the built-in agent first: two agents writing the same workspace
        // would race on the diff snapshots and the approval gate.
        {
            let mut guard = self.agent.lock().await;
            if let Some(agent) = guard.take() {
                agent.abort();
                let _ = self.store.save_messages(&self.meta.id, &agent.state().messages);
            }
        }

        let workspace = self.workspace_path.clone();
        let command = agent.command.clone();
        let args = crate::agent::acp::expand_agent_args(&agent);
        let env = crate::agent::acp::expand_agent_env(&agent);
        let mode = agent.mode.clone();
        let timeout = Duration::from_secs(
            crate::agent::acp::agent_timeout_secs(&agent).max(30),
        );
        // Handshake / session creation should fail fast rather than inheriting
        // a multi-hour prompt timeout and leaving the UI stuck on "starting".
        let handshake_timeout = timeout.min(Duration::from_secs(60));

        let label = if agent.name.trim().is_empty() {
            command.clone()
        } else {
            agent.name.clone()
        };
        self.bus.emit(
            "status",
            json!({
                "state": "running",
                "text": format!("正在启动外部 ACP agent「{label}」…"),
            }),
        );

        let (client, agent_info) = crate::agent::acp::Client::start(
            &command,
            &args,
            &workspace,
            handshake_timeout,
            &env,
        )
        .await
        .map_err(|e| anyhow!("启动外部 ACP agent「{label}」失败：{e}"))?;

        // ACP v1 gates image prompt blocks behind `promptCapabilities.image`.
        // Drop them with a visible warning when the agent didn't advertise it.
        let images_for_acp: &[PromptImage] = if agent_info.supports_image {
            &images
        } else {
            if !images.is_empty() {
                self.bus.emit(
                    "status",
                    json!({
                        "state": "running",
                        "text": format!(
                            "外部 ACP agent「{label}」不支持图片输入，已忽略 {} 张图片，继续按文字处理",
                            images.len()
                        ),
                    }),
                );
            }
            &[]
        };

        // Push the same capabilities the built-in agent would load: MCP servers
        // via ACP `session/new.mcpServers`, skills catalogue + AGENTS.md and a
        // bounded transcript digest via `session/prompt` (ACP v1 has no skills
        // or history field). Only the *summary* of MCP servers goes into the
        // event stream — env / headers values may carry API keys.
        let managed_mcp = self.managed_mcp.read().await.clone();
        let managed_skills = self.managed_skills.read().await.clone();
        let (mcp_servers, mcp_summary) =
            crate::agent::acp::build_mcp_servers(&workspace, &managed_mcp, &agent_info);
        let skills_context =
            crate::agent::acp::build_skills_context(&workspace, &managed_skills).await;
        let messages = self.store.read_messages(&self.meta.id).unwrap_or_default();
        let history_context =
            crate::agent::acp::build_history_context(&messages, crate::agent::acp::MAX_HISTORY_BYTES, &task);
        let prompt_text = crate::agent::acp::build_prompt_text(&skills_context, &history_context, &task);

        // Never echo env values (they can carry API keys); only the profile
        // label and the non-secret model / effort / mode identifiers go into
        // the event stream.
        self.bus.emit(
            "acp_started",
            json!({
                "agent": agent_info.name,
                "title": label,
                "version": agent_info.version,
                "command": command,
                "args": args,
                "model": agent.model,
                "effort": agent.effort,
                "mode": mode,
                "mcp_servers": mcp_summary,
            }),
        );

        self.bus.emit(
            "status",
            json!({
                "state": "running",
                "text": format!("外部 ACP agent「{label}」已连接，正在创建会话…"),
            }),
        );

        let session_id = client
            .new_session(&workspace, handshake_timeout, &mode, &mcp_servers)
            .await
            .map_err(|e| anyhow!("ACP session/new 失败：{e}"))?;

        self.bus.emit(
            "status",
            json!({
                "state": "running",
                "text": format!("外部 ACP agent「{label}」执行任务中（{}s 无进展超时）…", timeout.as_secs()),
            }),
        );

        self.bus.emit(
            "acp_prompt",
            json!({ "text": task, "image_count": images.len() }),
        );

        // Shared state for the callback closures: the external agent's streamed
        // text is accumulated so the handoff can carry its conclusion. A plain
        // std mutex: the callback is sync, and the critical section is a
        // string append — never long enough to justify blocking the executor.
        let collected = Arc::new(std::sync::Mutex::new(String::new()));
        let collected_for_update = collected.clone();
        // Each closure gets its own handle: `FnMut` closures are called more
        // than once, so a captured `Arc` must not be moved into either.
        let bus_for_update = self.bus.clone();
        let bus_for_inbound = self.bus.clone();
        let approvals = self.approvals.clone();
        let ws = workspace.clone();

        let outcome = client
            .prompt(
                &session_id,
                &prompt_text,
                images_for_acp,
                timeout,
                move |update| {
                    // `session/update` → rcode events on the original bus.
                    let update_obj = update.get("update").cloned().unwrap_or(update.clone());
                    crate::agent::acp::translate_update(&bus_for_update, &update_obj);
                    // Keep the agent's own words for the handoff summary — only the
                    // answer it showed the user. The reasoning chunks
                    // (agent_thought_chunk) stay in the timeline, but they must
                    // not end up inside the conclusion the next turn of the
                    // built-in agent reads.
                    let is_answer = update_obj.get("sessionUpdate").and_then(Value::as_str)
                        == Some("agent_message_chunk");
                    if let Some(text) = is_answer
                        .then(|| {
                            update_obj
                                .get("content")
                                .and_then(|c| c.get("text"))
                                .and_then(Value::as_str)
                        })
                        .flatten()
                    {
                        if let Ok(mut guard) = collected_for_update.lock() {
                            guard.push_str(text);
                            crate::agent::acp::truncate_utf8(&mut guard, 64 * 1024);
                        }
                    }
                },
                move |inbound| {
                    let approvals = approvals.clone();
                    let ws = ws.clone();
                    let bus = bus_for_inbound.clone();
                    Box::pin(async move {
                        let id = match &inbound {
                            crate::agent::acp::Inbound::Update(_) => Value::Null,
                            crate::agent::acp::Inbound::Permission { id, .. }
                            | crate::agent::acp::Inbound::ReadTextFile { id, .. }
                            | crate::agent::acp::Inbound::WriteTextFile { id, .. }
                            | crate::agent::acp::Inbound::Unsupported { id, .. } => id.clone(),
                        };
                        let result = match inbound {
                            crate::agent::acp::Inbound::Update(_) => Value::Null,
                            crate::agent::acp::Inbound::Permission { params, .. } => {
                                crate::agent::acp::handle_permission(&params, &approvals, &bus).await
                            }
                            crate::agent::acp::Inbound::ReadTextFile { params, .. } => {
                                crate::agent::acp::handle_read_text_file(&params, &ws).await
                            }
                            crate::agent::acp::Inbound::WriteTextFile { params, .. } => {
                                crate::agent::acp::handle_write_text_file(&params, &ws).await
                            }
                            crate::agent::acp::Inbound::Unsupported { method, .. } => json!({
                                "error": { "code": -32601, "message": format!("rcode 不支持 ACP 方法 {method}") }
                            }),
                        };
                        // `result` carries either a JSON-RPC `error` object
                        // (from fs path validation / unsupported methods) or
                        // an ACP `result` payload — put it in the right slot.
                        if let Some(err) = result.get("error") {
                            json!({ "jsonrpc": "2.0", "id": id, "error": err })
                        } else {
                            json!({ "jsonrpc": "2.0", "id": id, "result": result })
                        }
                    })
                },
            )
            .await;

        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(err) => {
                self.bus.emit(
                    "acp_failed",
                    json!({ "message": format!("ACP 接管失败：{err}") }),
                );
                return Err(anyhow!("ACP 接管失败：{err}"));
            }
        };

        // Prefer the streamed text; fall back to the result payload.
        let mut text = collected
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        if text.trim().is_empty() {
            text = outcome.text.clone();
        }
        let mut outcome = outcome;
        outcome.text = text;

        let handoff = crate::agent::acp::build_handoff(&agent_info, &outcome);

        self.bus.emit(
            "status",
            json!({ "state": "running", "text": "ACP 接管完成，正在并入本会话上下文…" }),
        );

        // Feed the conclusion into the model context: append it to the
        // transcript so the next `build_agent()` picks it up (invariant 13 —
        // the `messages` table is the model's context, the `events` table is
        // only for replay).
        self.append_handoff_to_context(&handoff).await?;

        self.bus.emit(
            "acp_finished",
            json!({
                "agent": agent_info.name,
                "title": label,
                "stop_reason": outcome.stop_reason,
                "text": outcome.text,
                "handoff": handoff,
            }),
        );
        Ok(())
    }

    /// The last real user request in this transcript, used as the task handed
    /// to the external agent when the caller did not supply one.
    pub async fn last_user_request(&self) -> Option<String> {
        let messages = self.store.read_messages(&self.meta.id).ok()?;
        for message in messages.iter().rev() {
            if let AgentMessage::User(user) = message {
                if let Some(text) = user.content.as_text() {
                    let trimmed = text.trim();
                    // Skip the injected memory-recall reminder.
                    if trimmed.is_empty()
                        || trimmed.starts_with("以下是与本次任务相关的历史记忆")
                    {
                        continue;
                    }
                    return Some(trimmed.to_string());
                }
            }
        }
        None
    }

    /// Append the ACP handoff note to the persisted transcript so the
    /// built-in agent continues with knowledge of what the external agent did.
    async fn append_handoff_to_context(&self, handoff: &str) -> Result<()> {
        // Drop the cached Agent FIRST: `invalidate()` persists the Agent's
        // in-memory transcript, which would overwrite the handoff row we are
        // about to write. Invalidating first, then writing, keeps the order
        // right (old transcript → handoff appended).
        self.invalidate().await;
        let mut messages = self.store.read_messages(&self.meta.id)?;
        messages.push(AgentMessage::User(UserMessage::new(
            UserContent::Text(handoff.to_string()),
            now_ms(),
        )));
        self.store.save_messages(&self.meta.id, &messages)?;
        Ok(())
    }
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

#[derive(Clone)]
pub(crate) struct RetryPolicy {
    /// Extra attempts after the first overload-style failure; `0` disables it.
    pub(crate) max_attempts: u32,
    pub(crate) interval: Duration,
    pub(crate) connect_timeout_secs: u64,
    /// Per-model call throttle; `None` sends without queueing.
    pub(crate) limiter: Option<Arc<crate::agent::ratelimit::RateLimiter>>,
    pub(crate) limits: crate::protocol::ModelRateLimit,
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
            let limiter = retry.limiter.clone();
            let limits = retry.limits.clone();
            let connect_timeout_secs = retry.connect_timeout_secs;
            tokio::spawn(async move {
                let mut attempt = 0u32;
                loop {
                    // Per-model call throttle: queue until this target may send
                    // again. Waiting is expected silence, so the connect
                    // watchdog window is moved past the wait (same rule as a
                    // retry backoff below); a cancel drops the queued call.
                    if let Some(limiter) = limiter.as_ref() {
                        let wait = limiter.wait_duration(&limits);
                        if wait > Duration::ZERO {
                            deadline_ms.store(
                                now_ms().max(0) as u64
                                    + wait.as_millis() as u64
                                    + connect_timeout_secs * 1_000,
                                Ordering::SeqCst,
                            );
                            bus.emit(
                                "status",
                                json!({
                                    "state": "retry",
                                    "text": crate::agent::ratelimit::waiting_text(&limits, wait),
                                }),
                            );
                        }
                        limiter.acquire(&limits, Some(&signal)).await;
                        if signal.is_cancelled() {
                            return;
                        }
                    }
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

/// The model that actually produced this message, for the timeline. Only an
/// assistant message carries one; tool results / custom notes are attributed
/// to the model that requested them via the surrounding assistant turn.
fn message_model(message: &AgentMessage) -> Option<&str> {
    match message {
        AgentMessage::Assistant(assistant) if !assistant.model.is_empty() => {
            Some(assistant.model.as_str())
        }
        _ => None,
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
                    "model": message_model(&message),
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
            AssistantMessageEvent::ThinkingDelta { delta, content_index, partial } => {
                // `partial` carries the model that is actually streaming, so the
                // timeline can attribute the reasoning row (the event itself is
                // otherwise model-agnostic).
                let model = if partial.model.is_empty() { None } else { Some(partial.model.clone()) };
                bus.emit("thinking_delta", json!({ "delta": delta, "index": content_index, "model": model }));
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
                    "model": message_model(&message),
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
