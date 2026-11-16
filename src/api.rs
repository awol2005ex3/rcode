//! HTTP + SSE surface. Static assets are compiled into the binary so the
//! server works from any working directory.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::anyhow;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, PRAGMA, HeaderValue};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response, sse::Event, sse::KeepAlive, sse::Sse};
use axum::{Json, Router, routing::get};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::context_stats;
use crate::events::EventBus;
use crate::protocol::{
    ApproveRequest, ConfigPatch, ConfigView, CreateSessionRequest, ModelView,
    DEFAULT_COMPACTION_RETAIN_RATIO, DEFAULT_COMPACTION_THRESHOLD_RATIO,
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_STREAM_IDLE_TIMEOUT_SECS, ChunkQuery, PathBody, PathQuery,
    PromptRequest, PromptImage, RenameSessionRequest, SessionMeta, SettingsPatch, SettingsView,
    SinceQuery, UploadIdBody, UploadInitBody, WireEvent,
    clamp_compaction_ratio, clamp_retry_attempts, clamp_retry_interval_secs, clamp_timeout_secs,
    now_ms,
};
use crate::session::{Session, SharedConfig, SharedFlag};
use crate::store::{GlobalDb, WorkspaceDb};

/// Cap on images attached to a single prompt. Vision models charge per image and
/// huge galleries blow the context window, so we truncate rather than reject.
const MAX_PROMPT_IMAGES: usize = 8;
/// A single inline image (base64) is capped so one request cannot carry an
/// unbounded payload; ~4 MiB of raw bytes ≈ 5.6 MiB base64.
const MAX_PROMPT_IMAGE_BYTES: usize = 4 * 1024 * 1024;

pub struct AppState {
    pub global: Arc<GlobalDb>,
    /// workspace id -> the per-workspace SQLite handle
    pub workspaces: RwLock<HashMap<String, Arc<WorkspaceDb>>>,
    /// Effective config resolved from the global DB (in-memory projection).
    pub config: SharedConfig,
    pub auto_approve: SharedFlag,
    pub sessions: RwLock<HashMap<String, Arc<Session>>>,
    /// In-flight chunked uploads keyed by `upload_id`; lives outside the
    /// workspace so half-uploaded blobs are never visible in the file tree.
    pub uploads: tokio::sync::Mutex<HashMap<String, crate::workspace::UploadSession>>,
    pub addr: String,
}

impl AppState {
    pub async fn workspace_path(&self) -> PathBuf {
        PathBuf::from(self.config.read().await.workspace.clone())
    }

    pub async fn workspace_db(&self, id: &str) -> Option<Arc<WorkspaceDb>> {
        self.workspaces.read().await.get(id).cloned()
    }
}

pub type SharedState = Arc<AppState>;

#[derive(Debug)]
pub struct ApiError(anyhow::Error);

impl From<anyhow::Error> for ApiError {
    fn from(value: anyhow::Error) -> Self {
        Self(value)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("{:#}", self.0) })),
        )
            .into_response()
    }
}

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/core.js", get(core_js))
        .route("/markdown.js", get(markdown_js))
        .route("/transcript.js", get(transcript_js))
        .route("/panels.js", get(panels_js))
        .route("/sessions.js", get(sessions_js))
        .route("/settings.js", get(settings_js))
        .route("/layout.js", get(layout_js))
        .route("/style.css", get(app_css))
        .route("/vendor/mermaid.min.js", get(mermaid_js))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/roles/reset", axum::routing::post(reset_roles))
        .route("/api/agents", get(get_agents).post(reload_agents))
        .route("/api/agents/mcp-tools", axum::routing::post(list_mcp_tools))
        .route(
            "/api/workspaces/{id}/activate",
            axum::routing::post(activate_workspace),
        )
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/{id}",
            axum::routing::put(rename_session).delete(delete_session),
        )
        .route("/api/sessions/{id}/events", get(sse_events))
        // Inline base64 images ride the JSON body; the 2 MiB default would
        // reject a single image, so raise the cap for this route only.
        .route(
            "/api/sessions/{id}/prompt",
            axum::routing::post(post_prompt).layer(DefaultBodyLimit::max(
                MAX_PROMPT_IMAGE_BYTES * MAX_PROMPT_IMAGES + 256 * 1024,
            )),
        )
        .route("/api/sessions/{id}/cancel", axum::routing::post(post_cancel))
        .route("/api/sessions/{id}/approve", axum::routing::post(post_approve))
        .route("/api/sessions/{id}/export", get(export_session))
        .route("/api/sessions/{id}/diffs", get(get_diffs))
        .route("/api/sessions/{id}/context-stats", get(get_context_stats))
        .route("/api/workspace/tree", get(get_tree))
        .route("/api/workspace/file", get(get_file))
        .route("/api/workspace/download", get(download_file))
        .route("/api/workspace/upload/init", axum::routing::post(upload_init))
        .route("/api/workspace/upload/chunk", axum::routing::post(upload_chunk))
        .route("/api/workspace/upload/complete", axum::routing::post(upload_complete))
        .route("/api/workspace/upload/abort", axum::routing::post(upload_abort))
        .route("/api/workspace/mkdir", axum::routing::post(mkdir))
        .route("/api/workspace/delete", axum::routing::post(delete_path))
        .route("/api/git/status", get(git_status))
        .route("/api/git/diff", get(git_diff))
        .route("/api/git/log", get(git_log))
        .route("/api/git/branches", get(git_branches))
        .route("/api/git/head-message", get(git_head_message))
        .route("/api/git/amend-check", get(git_amend_check))
        .route("/api/git/stage", axum::routing::post(git_stage))
        .route("/api/git/commit", axum::routing::post(git_commit))
        .route("/api/git/push", axum::routing::post(git_push))
        .route("/api/git/fetch", axum::routing::post(git_fetch))
        .route("/api/git/pull", axum::routing::post(git_pull))
        .route("/api/git/stash", axum::routing::post(git_stash))
        .route("/api/git/stash-pop", axum::routing::post(git_stash_pop))
        .route("/api/git/checkout", axum::routing::post(git_checkout))
        .route("/api/git/create-branch", axum::routing::post(git_create_branch))
        .route("/api/git/discard", axum::routing::post(git_discard))
        .route("/api/git/generate-message", axum::routing::post(git_generate_message))
        .with_state(state)
        .layer(middleware::from_fn(no_store))
}

/// Web assets are baked into the binary, so their URLs never change between
/// builds. Without an explicit no-store, the browser keeps serving an older
/// app.js (and even an older `/api/settings` JSON) after a rebuild, which
/// silently shows stale values in the UI.
async fn no_store(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store, max-age=0"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    res
}

// ---------------------------------------------------------------------------
// static assets
// ---------------------------------------------------------------------------

/// Every Web asset is baked into the binary and versioned by one shared
/// content hash. Any edit to any file changes the hash, so a cached app.js
/// (or a stale `/api/settings` JSON) can never survive a rebuild. New split
/// files MUST be listed here too, or their updates will never bust caches.
fn asset_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
    let assets: [&[u8]; 10] = [
        include_str!("../web/index.html").as_bytes(),
        include_str!("../web/app.js").as_bytes(),
        include_str!("../web/core.js").as_bytes(),
        include_str!("../web/markdown.js").as_bytes(),
        include_str!("../web/transcript.js").as_bytes(),
        include_str!("../web/panels.js").as_bytes(),
        include_str!("../web/sessions.js").as_bytes(),
        include_str!("../web/settings.js").as_bytes(),
        include_str!("../web/layout.js").as_bytes(),
        include_str!("../web/style.css").as_bytes(),
    ];
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for bytes in assets {
            for byte in bytes {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        format!("{hash:016x}")
    })
}

async fn index() -> Html<String> {
    Html(include_str!("../web/index.html").replace("__ASSET_V__", asset_version()))
}

fn js_response(source: &'static str) -> Response {
    (
        [("content-type", "application/javascript; charset=utf-8")],
        source,
    )
        .into_response()
}

async fn app_js() -> Response {
    js_response(include_str!("../web/app.js"))
}

async fn core_js() -> Response {
    js_response(include_str!("../web/core.js"))
}

async fn markdown_js() -> Response {
    js_response(include_str!("../web/markdown.js"))
}

async fn transcript_js() -> Response {
    js_response(include_str!("../web/transcript.js"))
}

async fn panels_js() -> Response {
    js_response(include_str!("../web/panels.js"))
}

async fn sessions_js() -> Response {
    js_response(include_str!("../web/sessions.js"))
}

async fn settings_js() -> Response {
    js_response(include_str!("../web/settings.js"))
}

async fn layout_js() -> Response {
    js_response(include_str!("../web/layout.js"))
}

async fn app_css() -> Response {
    (
        [("content-type", "text/css; charset=utf-8")],
        include_str!("../web/style.css"),
    )
        .into_response()
}

/// Vendored Mermaid library (UMD build), baked into the binary so diagram
/// rendering works fully offline with no runtime CDN dependency. Loaded on
/// demand by the client only when a ```mermaid block is present.
async fn mermaid_js() -> Response {
    (
        [("content-type", "application/javascript; charset=utf-8")],
        include_str!("../web/vendor/mermaid.min.js"),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// config / settings
// ---------------------------------------------------------------------------

/// Refresh the in-memory effective config and drop cached Agents so the next
/// prompt picks up a changed model / prompt / approval policy.
async fn refresh_config(state: &SharedState) -> Result<(), ApiError> {
    let cfg = state.global.effective_config()?;
    state
        .auto_approve
        .store(cfg.auto_approve, Ordering::Relaxed);
    *state.config.write().await = cfg;
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        session.invalidate().await;
    }
    Ok(())
}

async fn config_view(state: &SharedState) -> Result<ConfigView, ApiError> {
    let cfg = state.global.effective_config()?;
    let (active_model_id, _) = state.global.active_ids()?;
    Ok(ConfigView::from_config(
        &cfg,
        &state.addr,
        state
            .global
            .models()?
            .iter()
            .map(ModelView::from_config)
            .collect(),
        active_model_id,
        state.global.roles()?,
        state.global.active_role_id()?,
    ))
}

async fn get_config(State(state): State<SharedState>) -> Result<Json<ConfigView>, ApiError> {
    Ok(Json(config_view(&state).await?))
}

/// Legacy compatibility endpoint: only the misc KV settings are writable
/// here. Model / workspace profiles are managed via `/api/settings`.
async fn put_config(
    State(state): State<SharedState>,
    Json(patch): Json<ConfigPatch>,
) -> Result<Json<ConfigView>, ApiError> {
    if let Some(id) = patch.active_role_id {
        state.global.set_active_role(&id)?;
    }
    if let Some(id) = patch.active_model_id {
        state.global.set_active_model(&id)?;
    }
    if let Some(prompt) = patch.system_prompt {
        state.global.set_active_role_prompt(&prompt)?;
    }
    if let Some(value) = patch.auto_approve {
        state.global.set_config("auto_approve", &value.to_string())?;
    }
    if let Some(secs) = patch.connect_timeout_secs {
        state.global.set_config(
            "connect_timeout_secs",
            &clamp_timeout_secs(secs, DEFAULT_CONNECT_TIMEOUT_SECS).to_string(),
        )?;
    }
    if let Some(secs) = patch.stream_idle_timeout_secs {
        state.global.set_config(
            "stream_idle_timeout_secs",
            &clamp_timeout_secs(secs, DEFAULT_STREAM_IDLE_TIMEOUT_SECS).to_string(),
        )?;
    }
    if let Some(attempts) = patch.retry_max_attempts {
        state
            .global
            .set_config("retry_max_attempts", &clamp_retry_attempts(attempts).to_string())?;
    }
    if let Some(secs) = patch.retry_interval_secs {
        state.global.set_config(
            "retry_interval_secs",
            &clamp_retry_interval_secs(secs).to_string(),
        )?;
    }
    if let Some(value) = patch.compaction_enabled {
        state
            .global
            .set_config("compaction_enabled", &value.to_string())?;
    }
    if let Some(ratio) = patch.compaction_threshold_ratio {
        state.global.set_config(
            "compaction_threshold_ratio",
            &clamp_compaction_ratio(ratio, DEFAULT_COMPACTION_THRESHOLD_RATIO).to_string(),
        )?;
    }
    if let Some(ratio) = patch.compaction_retain_ratio {
        state.global.set_config(
            "compaction_retain_ratio",
            &clamp_compaction_ratio(ratio, DEFAULT_COMPACTION_RETAIN_RATIO).to_string(),
        )?;
    }
    refresh_config(&state).await?;
    Ok(Json(config_view(&state).await?))
}

async fn get_settings(
    State(state): State<SharedState>,
) -> Result<Json<SettingsView>, ApiError> {
    Ok(Json(state.global.settings_view()?))
}

/// Whole-settings replacement from the Settings panel. The browser sends back
/// the complete model/workspace/role lists; ids missing from a list are removed
/// from the config DB (per-workspace SQLite files are left on disk).
async fn put_settings(
    State(state): State<SharedState>,
    Json(mut patch): Json<SettingsPatch>,
) -> Result<Json<SettingsView>, ApiError> {
    let (current_model, current_workspace) = state.global.active_ids()?;
    let current_role = state.global.active_role_id()?;
    // A legacy client edits one prompt; when the role list is present it is
    // authoritative and the single-prompt field is ignored.
    let legacy_prompt = patch.system_prompt.take().filter(|_| patch.roles.is_none());
    let mut kv = HashMap::new();
    kv.insert(
        "active_model_id".to_string(),
        patch
            .active_model_id
            .filter(|s| !s.is_empty())
            .unwrap_or(current_model),
    );
    kv.insert(
        "active_workspace_id".to_string(),
        patch
            .active_workspace_id
            .filter(|s| !s.is_empty())
            .unwrap_or(current_workspace),
    );
    kv.insert(
        "active_role_id".to_string(),
        patch
            .active_role_id
            .filter(|s| !s.is_empty())
            .unwrap_or(current_role),
    );
    if let Some(value) = patch.auto_approve {
        kv.insert("auto_approve".to_string(), value.to_string());
    }
    if let Some(secs) = patch.connect_timeout_secs {
        kv.insert(
            "connect_timeout_secs".to_string(),
            clamp_timeout_secs(secs, DEFAULT_CONNECT_TIMEOUT_SECS).to_string(),
        );
    }
    if let Some(secs) = patch.stream_idle_timeout_secs {
        kv.insert(
            "stream_idle_timeout_secs".to_string(),
            clamp_timeout_secs(secs, DEFAULT_STREAM_IDLE_TIMEOUT_SECS).to_string(),
        );
    }
    if let Some(attempts) = patch.retry_max_attempts {
        kv.insert(
            "retry_max_attempts".to_string(),
            clamp_retry_attempts(attempts).to_string(),
        );
    }
    if let Some(secs) = patch.retry_interval_secs {
        kv.insert(
            "retry_interval_secs".to_string(),
            clamp_retry_interval_secs(secs).to_string(),
        );
    }
    if let Some(value) = patch.compaction_enabled {
        kv.insert("compaction_enabled".to_string(), value.to_string());
    }
    if let Some(ratio) = patch.compaction_threshold_ratio {
        kv.insert(
            "compaction_threshold_ratio".to_string(),
            clamp_compaction_ratio(ratio, DEFAULT_COMPACTION_THRESHOLD_RATIO).to_string(),
        );
    }
    if let Some(ratio) = patch.compaction_retain_ratio {
        kv.insert(
            "compaction_retain_ratio".to_string(),
            clamp_compaction_ratio(ratio, DEFAULT_COMPACTION_RETAIN_RATIO).to_string(),
        );
    }
    state
        .global
        .replace_settings(patch.models, patch.workspaces, patch.roles, kv)?;

    // A deleted id may have been active: resolve to a valid row and persist it.
    let (model_id, workspace_id) = state.global.active_ids()?;
    state.global.set_config("active_model_id", &model_id)?;
    state
        .global
        .set_config("active_workspace_id", &workspace_id)?;
    // Same for the active role; also refreshes the `system_prompt` mirror.
    state.global.normalize_active_role()?;
    if let Some(prompt) = legacy_prompt {
        state.global.set_active_role_prompt(&prompt)?;
    }

    let wanted = state.global.workspaces()?;
    {
        let mut dbs = state.workspaces.write().await;
        dbs.retain(|id, _| wanted.iter().any(|w| &w.id == id));
        for w in &wanted {
            if !dbs.contains_key(&w.id) {
                match WorkspaceDb::open(w) {
                    Ok(db) => {
                        dbs.insert(w.id.clone(), Arc::new(db));
                    }
                    Err(err) => tracing::warn!("open workspace {} failed: {err:#}", w.path),
                }
            }
        }
    }
    state
        .sessions
        .write()
        .await
        .retain(|_, session| wanted.iter().any(|w| w.id == session.meta.workspace_id));

    // Re-add sessions from every registered DB. Editing a workspace may change
    // its id, and re-adding a path brings back sessions stored on that disk.
    {
        let dbs = state.workspaces.read().await;
        let mut sessions = state.sessions.write().await;
        for db in dbs.values() {
            for meta in db.list_sessions()? {
                if !sessions.contains_key(&meta.id) {
                    sessions.insert(
                        meta.id.clone(),
                        Session::new(
                            db.clone(),
                            meta,
                            state.config.clone(),
                            state.auto_approve.clone(),
                        ),
                    );
                }
            }
        }
    }

    refresh_config(&state).await?;
    Ok(Json(state.global.settings_view()?))
}

/// Re-add deleted built-in roles and reset edited built-in prompts. Custom
/// roles survive; the active id and the mirrored prompt are re-normalised.
async fn reset_roles(State(state): State<SharedState>) -> Result<Json<ConfigView>, ApiError> {
    state.global.restore_builtin_roles()?;
    refresh_config(&state).await?;
    Ok(Json(config_view(&state).await?))
}

// ---------------------------------------------------------------------------
// agent capabilities: .agents/skills + .agents/mcp.json
// ---------------------------------------------------------------------------

/// Read-only discovery report. Deliberately does NOT connect to MCP servers:
/// the panel must stay fast and must never spawn user-configured processes
/// just because someone opened a tab.
async fn get_agents(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::capabilities::report(&workspace)))
}

/// Drop every cached Agent. The next prompt re-scans `.agents`, rebuilds the
/// tool set and reconnects MCP servers — no service restart required.
async fn reload_agents(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        session.invalidate().await;
    }
    Ok(Json(json!({ "ok": true })))
}

/// List one MCP server's tools on demand (the capabilities panel's expand
/// action). Unlike `GET /api/agents` this DOES connect — spawn an stdio child
/// or open an HTTP session — but only because the user explicitly asked; the
/// connection is dropped again once the list is returned.
async fn list_mcp_tools(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("缺少 name 参数"))?
        .to_string();
    let workspace = state.workspace_path().await;
    let cfg = state.config.read().await.clone();
    let timeout = Duration::from_secs(cfg.connect_timeout_secs.max(60));
    let tools = crate::mcp::list_server_tools(&workspace, &name, timeout)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(Json(json!({ "name": name, "tools": tools })))
}

async fn activate_workspace(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ws = state
        .global
        .workspace_by_id(&id)?
        .ok_or_else(|| ApiError(anyhow!("工作区 {id} 不存在")))?;
    state.global.set_config("active_workspace_id", &id)?;
    refresh_config(&state).await?;
    Ok(Json(json!({ "ok": true, "workspace": ws })))
}

// ---------------------------------------------------------------------------
// sessions
// ---------------------------------------------------------------------------

async fn find_session(state: &SharedState, id: &str) -> Result<Arc<Session>, ApiError> {
    state
        .sessions
        .read()
        .await
        .get(id)
        .cloned()
        .ok_or_else(|| ApiError(anyhow!("会话 {id} 不存在")))
}

/// Sessions are grouped by workspace; every registered workspace gets a group,
/// even when it has no sessions yet.
async fn list_sessions(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let workspaces = state.global.workspaces()?;
    let (_, active_id) = state.global.active_ids()?;
    let dbs = state.workspaces.read().await;
    let mut groups = Vec::new();
    for w in &workspaces {
        let sessions = match dbs.get(&w.id) {
            Some(db) => db.list_sessions()?,
            None => Vec::new(),
        };
        groups.push(json!({
            "id": w.id,
            "name": w.name,
            "path": w.path,
            "active": w.id == active_id,
            "sessions": sessions,
        }));
    }
    Ok(Json(json!({
        "groups": groups,
        "active_workspace_id": active_id,
    })))
}

async fn create_session(
    State(state): State<SharedState>,
    Json(req): Json<CreateSessionRequest>,
) -> Result<Json<Value>, ApiError> {
    let (_, ws_id) = state.global.active_ids()?;
    let ws = state
        .global
        .workspace_by_id(&ws_id)?
        .ok_or_else(|| ApiError(anyhow!("当前工作区不存在")))?;
    let db = state
        .workspace_db(&ws_id)
        .await
        .ok_or_else(|| ApiError(anyhow!("工作区数据库未就绪：{}", ws.path)))?;
    let cfg = state.global.effective_config()?;
    let meta = SessionMeta {
        id: format!("s-{}", Uuid::new_v4().simple()),
        title: req.title.unwrap_or_else(|| "新会话".into()),
        created_at: now_ms(),
        provider: cfg.provider.clone(),
        model: if cfg.provider == "faux" {
            "faux-script".into()
        } else {
            cfg.model_id.clone()
        },
        workspace_id: ws.id.clone(),
        workspace: ws.path.clone(),
    };
    db.save_meta(&meta)?;
    let session = Session::new(
        db,
        meta.clone(),
        state.config.clone(),
        state.auto_approve.clone(),
    );
    session.bus.emit(
        "session_created",
        json!({ "title": meta.title, "workspace": meta.workspace }),
    );
    state
        .sessions
        .write()
        .await
        .insert(meta.id.clone(), session);
    Ok(Json(json!(meta)))
}

fn short_title(text: &str) -> String {
    let clean: String = text
        .lines()
        .next()
        .unwrap_or(text)
        .chars()
        .take(26)
        .collect();
    if clean.is_empty() {
        "新会话".into()
    } else {
        clean
    }
}

async fn rename_session(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<RenameSessionRequest>,
) -> Result<Json<Value>, ApiError> {
    let title: String = req.title.trim().chars().take(80).collect();
    if title.is_empty() {
        return Err(ApiError(anyhow!("会话名称不能为空")));
    }
    let session = find_session(&state, &id).await?;
    session.rename(title.clone());
    let mut meta = session.meta.clone();
    meta.title = title;
    Ok(Json(json!(meta)))
}

async fn delete_session(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.write().await.remove(&id);
    if let Some(session) = session.as_ref() {
        // Abort first: a running agent's tail writes would otherwise leave
        // orphan event/message rows behind after the session row is gone.
        session.cancel().await;
        for _ in 0..100 {
            if !session.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        session.bus.mark_deleted();
        session.store.delete_session(&id)?;
    } else {
        // Session not in memory (e.g. workspace removed earlier): best effort.
        for db in state.workspaces.read().await.values() {
            let _ = db.delete_session(&id);
        }
    }
    Ok(Json(json!({ "ok": true })))
}

/// Reject oversized / empty / non-image attachments before they reach the model.
fn validate_prompt_image(image: &PromptImage) -> Result<(), ApiError> {
    if image.data.trim().is_empty() {
        return Err(ApiError(anyhow!("图片内容为空")));
    }
    if !image.mime_type.starts_with("image/") {
        return Err(ApiError(anyhow!(
            "仅支持图片附件（收到 {}）",
            image.mime_type
        )));
    }
    // base64 expands to 4 chars per 3 bytes; approximate the raw size so a
    // single attachment cannot carry an unbounded payload.
    let raw_len = image.data.len() * 3 / 4;
    if raw_len > MAX_PROMPT_IMAGE_BYTES {
        return Err(ApiError(anyhow!(
            "单张图片过大（约 {} MiB），请压缩后重试（上限 {} MiB）",
            raw_len / (1024 * 1024),
            MAX_PROMPT_IMAGE_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

async fn post_prompt(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<PromptRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id).await?;
    let text = req.text.trim().to_string();
    // Images may arrive with or without accompanying text; an image-only prompt
    // gets a short default caption so the model always has some instruction.
    let mut images = req.images;
    if images.len() > MAX_PROMPT_IMAGES {
        images.truncate(MAX_PROMPT_IMAGES);
    }
    for image in &images {
        validate_prompt_image(image)?;
    }
    let text = if text.is_empty() && !images.is_empty() {
        "请分析这张（些）图片。".to_string()
    } else {
        text
    };
    if text.is_empty() {
        return Err(ApiError(anyhow!("消息不能为空")));
    }
    if session.is_running() {
        return Err(ApiError(anyhow!("该会话正在运行中，请先等待或点击中断")));
    }
    if session.current_title() == "新会话" {
        session.rename(short_title(&text));
    }
    let runner = session.clone();
    tokio::spawn(async move {
        if let Err(err) = runner.run_prompt(text, images).await {
            runner
                .bus
                .emit("error", json!({ "message": format!("{err:#}") }));
            runner
                .bus
                .emit("status", json!({ "state": "idle", "text": "空闲" }));
        }
    });
    Ok(Json(json!({ "ok": true })))
}

async fn post_cancel(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id).await?;
    session.cancel().await;
    Ok(Json(json!({ "ok": true })))
}

async fn post_approve(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<ApproveRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id).await?;
    let resolved = session.approvals.resolve(&req.request_id, req.allow);
    Ok(Json(json!({ "ok": resolved })))
}

async fn get_diffs(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id).await?;
    let diffs: Vec<Value> = session
        .bus
        .history_since(0)
        .into_iter()
        .filter(|e| e.kind == "diff")
        .map(|e| json!({ "seq": e.seq, "ts": e.ts, "payload": e.payload }))
        .collect();
    Ok(Json(json!({ "diffs": diffs })))
}

/// Download the session transcript as a Markdown file. Reads the persisted
/// `messages` rows (the agent's own context), so a running session exports
/// everything committed so far without touching the event log.
async fn export_session(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let session = find_session(&state, &id).await?;
    let messages = session.store.read_messages(&id)?;
    let markdown = crate::export::format_session_markdown(&session.meta, &messages);
    let (ascii, encoded) = crate::export::content_disposition(&session.meta.title);
    let disposition = format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}");
    Ok((
        [
            (CONTENT_TYPE, "text/markdown; charset=utf-8"),
            (CONTENT_DISPOSITION, disposition.as_str()),
        ],
        markdown,
    )
        .into_response())
}

/// Context-window statistics for one session: real provider-reported token
/// usage from the persisted transcript, the current compaction pressure
/// against the model window, and the compaction history. Computed on demand
/// from `messages` + `events`, so it needs no extra storage.
async fn get_context_stats(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id).await?;
    let cfg = state.config.read().await.clone();
    let stats = context_stats::compute(&session.store, &session.bus, &cfg)?;
    Ok(Json(stats))
}

// ---------------------------------------------------------------------------
// SSE: replay from `?since=seq`, then live events
// ---------------------------------------------------------------------------

fn sse_event(event: &WireEvent) -> Event {
    Event::default()
        .event(event.kind.clone())
        .id(event.seq.to_string())
        .data(serde_json::to_string(event).unwrap_or_default())
}

async fn sse_events(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(query): Query<SinceQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let session = find_session(&state, &id).await?;
    let running_at_replay = session.is_running();
    let bus: Arc<EventBus> = session.bus.clone();
    let since = query.since.unwrap_or(0);

    let stream = async_stream::stream! {
        let mut rx = bus.tx.subscribe(); // subscribe before replay to avoid gaps
        let mut last = since;
        for event in bus.history_since(since) {
            last = event.seq;
            yield Ok::<_, Infallible>(sse_event(&event));
        }
        // Marks the replay→live boundary so the UI can settle its run state.
        yield Ok(Event::default()
            .event("replay_end")
            .data(json!({
                "type": "replay_end",
                "payload": { "running": running_at_replay }
            }).to_string()));
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.tick().await;
        loop {
            tokio::select! {
                received = rx.recv() => {
                    match received {
                        Ok(event) => {
                            if event.seq > last {
                                last = event.seq;
                                yield Ok(sse_event(&event));
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            for event in bus.history_since(last) {
                                if event.seq > last {
                                    last = event.seq;
                                    yield Ok(sse_event(&event));
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = heartbeat.tick() => {
                    yield Ok(Event::default().comment("ping"));
                }
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    ))
}

// ---------------------------------------------------------------------------
// workspace
// ---------------------------------------------------------------------------

async fn get_tree(
    State(state): State<SharedState>,
    Query(query): Query<PathQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::workspace::tree(
        &workspace,
        query.path.as_deref(),
    )?))
}

async fn get_file(
    State(state): State<SharedState>,
    Query(query): Query<PathQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    let path = query.path.ok_or_else(|| ApiError(anyhow!("缺少 path 参数")))?;
    Ok(Json(crate::workspace::read_file(&workspace, &path)?))
}

/// Stream a workspace file to the browser as a download attachment. The file
/// name is RFC 5987 encoded so non-ASCII names survive the header.
async fn download_file(
    State(state): State<SharedState>,
    Query(query): Query<PathQuery>,
) -> Result<Response, ApiError> {
    let workspace = state.workspace_path().await;
    let rel = query.path.ok_or_else(|| ApiError(anyhow!("缺少 path 参数")))?;
    let (bytes, mime, name) = crate::workspace::download_file(&workspace, &rel)?;
    let byte_len = bytes.len();
    // ASCII-safe fallback plus the UTF-8 encoded real name.
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii() && !c.is_control() { c } else { '_' })
        .collect();
    let mut encoded = String::with_capacity(name.len() * 3);
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    let disposition = format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"
    );
    let mut res = (
        StatusCode::OK,
        [
            (CONTENT_TYPE, mime.as_str()),
            (CONTENT_DISPOSITION, disposition.as_str()),
        ],
        bytes,
    )
        .into_response();
    // The no_store middleware already sets Cache-Control, but an explicit
    // content length helps the browser show download progress.
    if let Ok(len) = HeaderValue::from_str(&byte_len.to_string()) {
        res.headers_mut().insert(CONTENT_LENGTH, len);
    }
    Ok(res)
}

/// Chunked upload, mirroring http_file_server_rs: the browser splits a large
/// file client-side and streams it as many small raw-body requests. `init`
/// opens a temp file outside the workspace, `chunk` appends each piece in
/// order, `complete` atomically renames it into place, `abort` cleans up.
/// This keeps any single request tiny instead of buffering a whole file.
async fn upload_init(
    State(state): State<SharedState>,
    Json(body): Json<UploadInitBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    let tmp_dir = workspace.join(".rcode").join("uploads");
    let mut uploads = state.uploads.lock().await;
    let result = crate::workspace::upload_init(
        &workspace,
        &tmp_dir,
        &body.path,
        body.total_chunks,
        body.overwrite,
        &mut uploads,
    )?;
    Ok(Json(result))
}

async fn upload_chunk(
    State(state): State<SharedState>,
    Query(params): Query<ChunkQuery>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let upload_id = params
        .upload_id
        .ok_or_else(|| ApiError(anyhow!("缺少 upload_id")))?;
    let index = params
        .chunk_index
        .ok_or_else(|| ApiError(anyhow!("缺少 chunk_index")))?;
    let mut uploads = state.uploads.lock().await;
    crate::workspace::upload_chunk(&mut uploads, &upload_id, index, &body)?;
    Ok(Json(json!({ "ok": true })))
}

async fn upload_complete(
    State(state): State<SharedState>,
    Json(body): Json<UploadIdBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    let mut uploads = state.uploads.lock().await;
    let result = crate::workspace::upload_complete(&workspace, &mut uploads, &body.upload_id)?;
    Ok(Json(result))
}

async fn upload_abort(
    State(state): State<SharedState>,
    Json(body): Json<UploadIdBody>,
) -> Result<Json<Value>, ApiError> {
    let mut uploads = state.uploads.lock().await;
    crate::workspace::upload_abort(&mut uploads, &body.upload_id);
    Ok(Json(json!({ "ok": true })))
}

/// Create a directory (and missing parents) inside the workspace.
async fn mkdir(
    State(state): State<SharedState>,
    Json(body): Json<PathBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::workspace::create_dir(&workspace, &body.path)?))
}

/// Delete a file or directory (recursive) inside the workspace. This is the
/// browser's explicit destructive action, confirmed client-side first.
async fn delete_path(
    State(state): State<SharedState>,
    Json(body): Json<PathBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::workspace::delete_path(&workspace, &body.path)?))
}

// ---------------------------------------------------------------------------
// git (read-only panel backend; port of dsh-git status / diff / log)
// ---------------------------------------------------------------------------

/// One changed path for the diff viewer. `orig_path` is supplied for a rename
/// (the old path the staged diff is measured against).
#[derive(Debug, Deserialize)]
pub struct GitDiffQuery {
    pub path: String,
    pub orig_path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GitLogQuery {
    pub count: Option<usize>,
}

// --- mutating git endpoints: request bodies ---

#[derive(Debug, Deserialize)]
pub struct GitCommitBody {
    pub message: String,
    #[serde(default)]
    pub amend: bool,
}

#[derive(Debug, Deserialize)]
pub struct GitGenerateBody {
    /// Which changes to draft from: staged / unstaged / all.
    pub mode: String,
    /// Optional plain language name; absent / "auto" follows repo conventions.
    #[serde(default)]
    pub language: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GitStashBody {
    pub message: Option<String>,
    #[serde(default)]
    pub include_untracked: bool,
}

#[derive(Debug, Deserialize)]
pub struct GitRefBody {
    pub ref_: String,
}

#[derive(Debug, Deserialize)]
pub struct GitBranchBody {
    pub branch: String,
    pub base: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GitTargetBody {
    pub target: String,
}

async fn git_status(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::status(&workspace).await?))
}

async fn git_diff(
    State(state): State<SharedState>,
    Query(query): Query<GitDiffQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    // Workspace-relative path; safe_join rejects absolute paths and `..`.
    crate::workspace::safe_join(&workspace, &query.path)?;
    if let Some(orig) = query.orig_path.as_deref() {
        crate::workspace::safe_join(&workspace, orig)?;
    }
    Ok(Json(crate::git::diff(&workspace, &query.path, query.orig_path.as_deref()).await?))
}

async fn git_log(
    State(state): State<SharedState>,
    Query(query): Query<GitLogQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::log(&workspace, query.count.unwrap_or(20)).await?))
}

// --- git mutations (Web UI confirms before calling) ---

async fn git_stage(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::stage(&workspace).await?))
}

async fn git_commit(
    State(state): State<SharedState>,
    Json(body): Json<GitCommitBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::commit(&workspace, &body.message, body.amend).await?))
}

async fn git_head_message(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::head_message(&workspace).await?))
}

/// AI-drafted commit message. Uses the active model profile directly (no
/// Session/Agent), so nothing is written to the session log or message history.
async fn git_generate_message(
    State(state): State<SharedState>,
    Json(body): Json<GitGenerateBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    let cfg = state.config.read().await.clone();
    Ok(Json(crate::git::generate_message(
        &workspace,
        &cfg,
        &body.mode,
        body.language.as_deref(),
    ).await?))
}

async fn git_amend_check(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::amend_check(&workspace).await?))
}

async fn git_push(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::push(&workspace).await?))
}

async fn git_stash(
    State(state): State<SharedState>,
    Json(body): Json<GitStashBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::stash(
        &workspace,
        body.message.as_deref(),
        body.include_untracked,
    ).await?))
}

async fn git_stash_pop(
    State(state): State<SharedState>,
    Json(body): Json<GitRefBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::stash_pop(&workspace, &body.ref_).await?))
}

async fn git_fetch(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::fetch(&workspace).await?))
}

async fn git_pull(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::pull(&workspace).await?))
}

async fn git_branches(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::branches(&workspace).await?))
}

async fn git_checkout(
    State(state): State<SharedState>,
    Json(body): Json<GitTargetBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::checkout(&workspace, &body.target).await?))
}

async fn git_create_branch(
    State(state): State<SharedState>,
    Json(body): Json<GitBranchBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::git::create_branch(&workspace, &body.branch, body.base.as_deref()).await?))
}

async fn git_discard(
    State(state): State<SharedState>,
    Json(body): Json<PathBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    // Reject absolute paths and `..`.
    crate::workspace::safe_join(&workspace, &body.path)?;
    Ok(Json(crate::git::discard(&workspace, &body.path).await?))
}
