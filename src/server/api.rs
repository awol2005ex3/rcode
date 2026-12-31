//! HTTP + SSE surface. Static assets are compiled into the binary so the
//! server works from any working directory.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::anyhow;
use axum::extract::FromRef;
use axum::extract::FromRequestParts;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, PRAGMA, SET_COOKIE, HeaderValue};
use axum::http::request::Parts;
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response, sse::Event, sse::KeepAlive, sse::Sse};
use axum::{Json, Router, routing::get};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::auth::{self, AuthConfig, AuthRuntime, AuthView, Principal};
use crate::context_stats;
use crate::events::EventBus;
use crate::protocol::{
    AcpTakeoverRequest, AnswerRequest, AppConfig, ApproveRequest, ConfigPatch, ConfigView,
    CreateSessionRequest, ForkSessionRequest, ModelView,
    DEFAULT_COMPACTION_RETAIN_RATIO, DEFAULT_COMPACTION_THRESHOLD_RATIO,
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_STREAM_IDLE_TIMEOUT_SECS, ChunkQuery,
    CapabilityImportBody, CapabilityImportOneBody, CapabilityToggleBody, GrantBody, McpUpsertBody,
    PathBody, PathQuery, SearchQuery,
    PromptRequest, PromptImage, RenameSessionRequest,
    RollbackBody, SessionMeta, SettingsPatch, SettingsView, SinceQuery, SkillUpsertBody, UploadIdBody,
    UploadInitBody, WireEvent, clamp_compaction_ratio, clamp_max_tokens, clamp_retry_attempts,
    clamp_retry_interval_secs, clamp_timeout_secs, now_ms,
};
use crate::session::{Session, SharedConfig, SharedFlag};
use crate::store::{GlobalDb, WorkspaceDb};

/// Cap on images attached to a single prompt. Vision models charge per image and
/// huge galleries blow the context window, so we truncate rather than reject.
const MAX_PROMPT_IMAGES: usize = 8;
/// A single inline image (base64) is capped so one request cannot carry an
/// unbounded payload; ~4 MiB of raw bytes ≈ 5.6 MiB base64.
const MAX_PROMPT_IMAGE_BYTES: usize = 4 * 1024 * 1024;
/// JSON body cap for routes carrying inline base64 images (prompt / ACP takeover).
const PROMPT_BODY_LIMIT: usize = MAX_PROMPT_IMAGE_BYTES * MAX_PROMPT_IMAGES + 256 * 1024;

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
    /// Auth config + revoked tickets. Config is a DB-backed projection kept in
    /// memory; runtime revocations are process-local (a restart logs everyone out).
    pub auth: RwLock<AuthConfig>,
    pub auth_runtime: std::sync::Mutex<AuthRuntime>,
    pub addr: String,
    /// Frontend-only plugin snapshot (manifest + JS/CSS assets), discovered at
    /// startup from ~/.rcode/plugins and any --plugins-dir roots.
    pub plugins: Arc<crate::plugins::Discovered>,
    /// Per-model call throttle, shared by every session and auxiliary model
    /// call (sub-agents, compaction summaries, git drafts) of this process.
    pub limiter: Arc<crate::agent::ratelimit::RateLimiter>,
}

impl AppState {
    pub async fn workspace_path(&self) -> PathBuf {
        PathBuf::from(self.config.read().await.workspace.clone())
    }

    pub async fn workspace_db(&self, id: &str) -> Option<Arc<WorkspaceDb>> {
        self.workspaces.read().await.get(id).cloned()
    }

    /// Workspace root together with its DB handle. Used by workspace-scoped
    /// capability handlers: admin manages the active workspace, while a regular
    /// user is pinned to the temp workspace created by `workspace_for`.
    pub async fn workspace_db_for(&self, user: &Principal) -> anyhow::Result<(PathBuf, Arc<WorkspaceDb>)> {
        let path = self.workspace_for(user).await?;
        let enforced = self.auth.read().await.enabled;
        let id = if !enforced || user.is_admin() {
            // Admin runs on the active workspace; taking its id avoids false
            // negatives from path spellings (separators, trailing slash, ...).
            self.global.active_ids()?.1
        } else {
            self.global
                .workspaces()?
                .into_iter()
                .find(|w| PathBuf::from(&w.path) == path)
                .map(|w| w.id)
                .ok_or_else(|| anyhow!("工作区未在配置中注册：{}", path.display()))?
        };
        let db = self
            .workspace_db(&id)
            .await
            .ok_or_else(|| anyhow!("工作区数据库未打开：{}", id))?;
        Ok((path, db))
    }

    /// Admin runs on the globally active model/role; a CAS user runs on the
    /// defaults configured by the admin. Timeouts and other KV settings stay
    /// global for everyone.
    pub async fn effective_config_for(&self, user: &Principal) -> anyhow::Result<AppConfig> {
        let enforced = self.auth.read().await.enabled;
        if enforced && !user.is_admin() {
            return self.global.effective_config_for_user();
        }
        self.global.effective_config()
    }

    /// Workspace root for a given identity. Only regular users are locked to
    /// `/tmp/<username>/workspace`; admin uses the configured active workspace.
    /// For a locked user the directory + workspace row + DB handle are created
    /// on first use, so no setup step is required by the admin.
    pub async fn workspace_for(&self, user: &Principal) -> anyhow::Result<PathBuf> {
        if user.is_admin() {
            return Ok(self.workspace_path().await);
        }
        let name = safe_username(&user.username);
        let root = std::env::temp_dir().join(&name).join("workspace");
        let ws = self.global.ensure_workspace(&root, &format!("{} 的工作区", user.username))?;
        {
            let mut dbs = self.workspaces.write().await;
            if !dbs.contains_key(&ws.id) {
                dbs.insert(ws.id.clone(), Arc::new(WorkspaceDb::open(&ws)?));
            }
        }
        Ok(root)
    }

    /// A principal may only touch a session it owns. Returns false for unowned
    /// (pre-auth) sessions once auth is enabled — including for admin.
    pub async fn owns_session(&self, user: &Principal, session_id: &str) -> anyhow::Result<bool> {
        let enforced = self.auth.read().await.enabled;
        if !enforced {
            return Ok(true);
        }
        Ok(self.global.session_owner(session_id)?.as_deref() == Some(user.username.as_str()))
    }
}

/// Keep the locked directory name a single safe path component (no traversal).
fn safe_username(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .collect();
    if cleaned.is_empty() { "user".into() } else { cleaned }
}

/// Auth-free requests get an implicit admin so old installs behave identically.
fn implicit_principal(cfg: &AuthConfig) -> Principal {
    Principal::new("admin", "admin", "local", cfg.session_ttl_secs)
}

/// axum extractor: resolves the signed-cookie identity (or implicit admin when
/// auth is off) and rejects unauthenticated API calls with 401.
#[derive(Clone)]
pub struct CurrentUser(pub Principal);

impl<S> FromRequestParts<S> for CurrentUser
where
    S: Send + Sync,
    SharedState: axum::extract::FromRef<S>,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        // auth_gate already resolved and injected the identity for every
        // protected route; just read it back.
        if let Some(p) = parts.extensions.get::<Principal>() {
            return Ok(CurrentUser(p.clone()));
        }
        // Auth routes themselves are public but may still want the identity.
        let state = SharedState::from_ref(state);
        let cfg = state.auth.read().await.clone();
        if !cfg.enabled {
            return Ok(CurrentUser(implicit_principal(&cfg)));
        }
        let token = auth::cookie_value(&parts.headers, auth::AUTH_COOKIE)
            .ok_or_else(|| ApiError::unauthorized("未登录"))?;
        let runtime = state.auth_runtime.lock().unwrap_or_else(|e| e.into_inner());
        let principal = auth::verify_token(&cfg, &runtime, &token)
            .ok_or_else(|| ApiError::unauthorized("登录已失效，请重新登录"))?;
        Ok(CurrentUser(principal))
    }
}

pub type SharedState = Arc<AppState>;

#[derive(Debug)]
pub struct ApiError(anyhow::Error, StatusCode);

impl From<anyhow::Error> for ApiError {
    fn from(value: anyhow::Error) -> Self {
        Self(value, StatusCode::BAD_REQUEST)
    }
}

impl ApiError {
    /// Default 400 helper for the many existing `ApiError::bad(anyhow!(...))` sites.
    fn bad(msg: impl Into<anyhow::Error>) -> Self {
        Self(msg.into(), StatusCode::BAD_REQUEST)
    }
    /// 401 so the browser can redirect to the login screen.
    fn unauthorized(msg: impl std::fmt::Display) -> Self {
        Self(anyhow!("{}", msg), StatusCode::UNAUTHORIZED)
    }
    /// 403 for authenticated users who lack the required role.
    fn forbidden(msg: impl std::fmt::Display) -> Self {
        Self(anyhow!("{}", msg), StatusCode::FORBIDDEN)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.1,
            Json(json!({ "error": format!("{:#}", self.0) })),
        )
            .into_response()
    }
}

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/favicon.ico", get(favicon_icon))
        .route("/app.js", get(app_js))
        .route("/core.js", get(core_js))
        .route("/login.js", get(login_js))
        .route("/markdown.js", get(markdown_js))
        .route("/transcript.js", get(transcript_js))
        .route("/panels.js", get(panels_js))
        .route("/panels-timeline.js", get(panels_timeline_js))
        .route("/panels-files.js", get(panels_files_js))
        .route("/panels-capabilities.js", get(panels_capabilities_js))
        .route("/panels-context.js", get(panels_context_js))
        .route("/panels-git.js", get(panels_git_js))
        .route("/panels-git-dialogs.js", get(panels_git_dialogs_js))
        .route("/panels-bench.js", get(panels_bench_js))
        .route("/sessions.js", get(sessions_js))
        .route("/search.js", get(search_js))
        .route("/settings.js", get(settings_js))
        .route("/settings-list.js", get(settings_list_js))
        .route("/settings-auth.js", get(settings_auth_js))
        .route("/settings-capabilities.js", get(settings_capabilities_js))
        .route("/settings-versions.js", get(settings_versions_js))
        .route("/layout.js", get(layout_js))
        .route("/plugins.js", get(plugins_js))
        .route("/style.css", get(app_css))
        .route("/voice.js", get(voice_js))
        .route("/tinyasr/worker.js", get(tinyasr_worker_js))
        .route("/tinyasr/{*path}", get(tinyasr_asset))
        .route("/vendor/mermaid.min.js", get(mermaid_js))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/roles/reset", axum::routing::post(reset_roles))
        .route("/api/agents", get(get_agents).post(reload_agents))
        .route("/api/agents/mcp-tools", axum::routing::post(list_mcp_tools))
        .route("/api/capabilities/mcp", axum::routing::get(list_managed_mcp).post(upsert_managed_mcp))
        .route("/api/capabilities/mcp/{id}", axum::routing::delete(delete_managed_mcp))
        .route("/api/capabilities/mcp/{id}/versions", axum::routing::get(list_mcp_versions))
        .route("/api/capabilities/mcp/{id}/versions/{version}", axum::routing::get(get_mcp_version))
        .route("/api/capabilities/mcp/{id}/rollback", axum::routing::post(rollback_managed_mcp))
        .route("/api/capabilities/skills", axum::routing::get(list_managed_skills).post(upsert_managed_skill))
        .route("/api/capabilities/skills/{id}", axum::routing::delete(delete_managed_skill))
        .route("/api/capabilities/skills/{id}/versions", axum::routing::get(list_skill_versions))
        .route("/api/capabilities/skills/{id}/versions/{version}", axum::routing::get(get_skill_version))
        .route("/api/capabilities/skills/{id}/rollback", axum::routing::post(rollback_managed_skill))
        .route("/api/capabilities/grants", axum::routing::get(list_grants).post(set_grant))
        // Workspace-scoped capabilities. Kept under /api/capabilities/ so the
        // existing admin-only auth_gate rule covers them automatically.
        .route("/api/capabilities/workspace/mcp", axum::routing::get(list_workspace_mcp))
        .route("/api/capabilities/workspace/skills", axum::routing::get(list_workspace_skills))
        .route("/api/capabilities/workspace/toggle", axum::routing::post(toggle_workspace_capability))
        .route("/api/capabilities/workspace/import", axum::routing::post(import_workspace_capabilities))
        .route("/api/capabilities/workspace/import-one", axum::routing::post(import_one_workspace_capability))
        .route("/api/capabilities/workspace/{kind}/{id}", axum::routing::delete(delete_workspace_capability))
        .route("/api/capabilities/workspace/{kind}/{id}/versions", axum::routing::get(workspace_cap_versions))
        .route("/api/capabilities/workspace/{kind}/{id}/versions/{version}", axum::routing::get(workspace_cap_version))
        .route("/api/capabilities/workspace/{kind}/{id}/rollback", axum::routing::post(workspace_cap_rollback))
        .route("/api/plugins", get(get_plugins))
        .route("/api/plugins/asset", get(get_plugin_asset))
        // benchmark evaluation
        .route("/api/bench/datasets", get(bench_datasets).post(bench_dataset_upload))
        .route("/api/bench/datasets/{id}", get(bench_dataset_detail).delete(bench_dataset_delete))
        .route("/api/bench/datasets/{id}/export", get(bench_dataset_export))
        .route("/api/bench/datasets/template", get(bench_dataset_template))
        .route("/api/bench/runs", get(bench_runs).post(bench_run_start))
        .route("/api/bench/runs/{id}", get(bench_run_detail).delete(bench_run_delete))
        .route("/api/bench/runs/{id}/export", get(bench_run_export))
        .route("/api/bench/results/{id}", axum::routing::patch(bench_result_manual))
        .route("/api/bench/compare", axum::routing::post(bench_compare))
        .route("/api/bench/models", get(bench_models))
        .route("/api/bench/capabilities", get(bench_capabilities))
        .route(
            "/api/workspaces/{id}/activate",
            axum::routing::post(activate_workspace),
        )
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/{id}",
            axum::routing::put(rename_session).delete(delete_session),
        )
        .route("/api/sessions/{id}/fork", axum::routing::post(fork_session))
        .route("/api/sessions/{id}/events", get(sse_events))
        // Inline base64 images ride the JSON body; the 2 MiB default would
        // reject a single image, so raise the cap for these routes only.
        .route(
            "/api/sessions/{id}/prompt",
            axum::routing::post(post_prompt).layer(DefaultBodyLimit::max(PROMPT_BODY_LIMIT)),
        )
        .route("/api/sessions/{id}/cancel", axum::routing::post(post_cancel))
        .route(
            "/api/sessions/{id}/acp/takeover",
            axum::routing::post(post_acp_takeover)
                .layer(DefaultBodyLimit::max(PROMPT_BODY_LIMIT)),
        )
        .route("/api/sessions/{id}/approve", axum::routing::post(post_approve))
        .route("/api/sessions/{id}/answer", axum::routing::post(post_answer))
        .route("/api/sessions/{id}/export", get(export_session))
        .route("/api/sessions/{id}/diffs", get(get_diffs))
        .route("/api/sessions/{id}/context-stats", get(get_context_stats))
        .route("/api/search/sessions", get(search_sessions))
        .route("/api/sessions/{id}/search", get(search_one_session))
        .route("/api/memory", get(get_memory))
        .route("/api/memory/promote", axum::routing::post(promote_memory))
        .route("/api/memory/{id}", axum::routing::delete(delete_memory))
        .route("/api/workspace/tree", get(get_tree))
        .route("/api/workspace/file", get(get_file))
        .route("/api/workspace/search", get(workspace_search))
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
        .route("/api/git/show", get(git_show))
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
        .route("/api/git/init", axum::routing::post(git_init))
        .route("/api/git/identity", get(git_get_identity).post(git_set_identity))
        .route("/api/git/remotes", get(git_remotes).post(git_add_remote))
        .route("/api/git/remote-remove", axum::routing::post(git_remove_remote))
        .route("/api/git/generate-message", axum::routing::post(git_generate_message))
        // auth: public session probe + login endpoints, CAS flow, logout
        .route("/api/auth/session", get(auth_session))
        .route("/api/auth/login", axum::routing::post(auth_login))
        .route("/api/auth/logout", axum::routing::post(auth_logout))
        .route("/api/auth/settings", get(auth_get_settings).put(auth_put_settings))
        .route("/api/auth/cas/login", get(auth_cas_login))
        .route("/api/auth/cas/callback", get(auth_cas_callback))
        .route("/api/auth/cas/test", axum::routing::post(auth_cas_test))
        .route("/api/auth/ldap/test", axum::routing::post(auth_ldap_test))
        .route("/api/auth/oauth2/login", get(auth_oauth2_login))
        .route("/api/auth/oauth2/callback", get(auth_oauth2_callback))
        .route("/api/auth/oauth2/test", axum::routing::post(auth_oauth2_test))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state, auth_gate))
        .layer(middleware::from_fn(no_store))
}

/// Gate every `/api/*` call. Auth routes and static assets stay public so the
/// login screen can load. With auth off everything is an implicit admin. The
/// resolved principal is put in extensions for `CurrentUser` to pick up.
async fn auth_gate(State(state): State<SharedState>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    // Auth endpoints are public EXCEPT /api/auth/settings (admin-only config).
    let public = path.starts_with("/api/auth/") && path != "/api/auth/settings";
    if !path.starts_with("/api/") || public {
        return next.run(req).await;
    }
    let cfg = state.auth.read().await.clone();
    let principal = if !cfg.enabled {
        implicit_principal(&cfg)
    } else {
        let token = auth::cookie_value(req.headers(), auth::AUTH_COOKIE);
        let had_cookie = token.is_some();
        let verified = {
            let runtime = state.auth_runtime.lock().unwrap_or_else(|e| e.into_inner());
            token.and_then(|t| auth::verify_token(&cfg, &runtime, &t))
        };
        match verified {
            Some(p) => p,
            None => {
                eprintln!(
                    "[AUTH-DBG] GATE 401: {} {} (had_cookie={})",
                    req.method(),
                    path,
                    had_cookie
                );
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "未登录或登录已失效" })),
                )
                    .into_response();
            }
        }
    };
    // Settings-style endpoints are admin-only. Model/role switching via
    // `/api/config` PUT is also privileged; GET stays readable for the topbar.
    // `/api/agents/mcp-tools` is intentionally NOT admin-only: it is the
    // read-only "expand a server card" action for the capabilities panel, and
    // `list_server_tools` only resolves file-based (`~/.agents` / workspace)
    // servers — those are never authorisable, so every identity may list them.
    let admin_only = path == "/api/settings"
        || path == "/api/auth/settings"
        || path == "/api/roles/reset"
        || path.starts_with("/api/capabilities/")
        || (path == "/api/config" && req.method() == axum::http::Method::PUT)
        || (path == "/api/agents" && req.method() == axum::http::Method::POST)
        || (path.starts_with("/api/workspaces/") && path.ends_with("/activate"));
    if admin_only && !principal.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "仅管理员可执行此操作" })),
        )
            .into_response();
    }
    req.extensions_mut().insert(principal);
    next.run(req).await
}

/// Web assets are baked into the binary, so their URLs never change between
/// builds. Without an explicit no-store, the browser keeps serving an older
/// app.js (and even an older `/api/settings` JSON) after a rebuild, which
/// silently shows stale values in the UI.
async fn no_store(req: Request, next: Next) -> Response {
    // tinyasr WASM/model files are large (~37 MiB) and immutable; their handler
    // sets a long-lived Cache-Control instead of the no-store used for app assets.
    let skip = req.uri().path().starts_with("/tinyasr/");
    let mut res = next.run(req).await;
    if !skip {
        let headers = res.headers_mut();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store, max-age=0"));
        headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    }
    res
}

// ---------------------------------------------------------------------------
// authentication (public endpoints)
// ---------------------------------------------------------------------------

/// Current login state — always public so the SPA can decide whether to show
/// the login screen. Never exposes secrets.
async fn auth_session(
    State(state): State<SharedState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<AuthView>, ApiError> {
    let cfg = state.auth.read().await.clone();
    let principal = if !cfg.enabled {
        Some(implicit_principal(&cfg))
    } else {
        let raw = auth::cookie_value(&headers, auth::AUTH_COOKIE);
        let got = raw.clone().and_then(|t| {
            let rt = state.auth_runtime.lock().unwrap_or_else(|e| e.into_inner());
            auth::verify_token(&cfg, &rt, &t)
        });
        eprintln!(
            "[AUTH-DBG] session: has_cookie={} authed={}",
            raw.is_some(),
            got.is_some()
        );
        got
    };
    Ok(Json(AuthView::from_config(&cfg, principal.as_ref())))
}

/// Admin-only auth configuration view (secrets masked / omitted).
async fn auth_get_settings(
    State(state): State<SharedState>,
    _user: CurrentUser,
) -> Result<Json<AuthView>, ApiError> {
    let cfg = state.auth.read().await.clone();
    Ok(Json(AuthView::from_config(&cfg, None)))
}

#[derive(Debug, Deserialize)]
struct AuthSettingsPatch {
    enabled: bool,
    admin_user: Option<String>,
    /// empty = keep current password; "-" = clear; otherwise set new
    admin_password: Option<String>,
    user_mode: Option<String>,
    session_ttl_secs: Option<u64>,
    cas_server_url: Option<String>,
    cas_login_path: Option<String>,
    cas_validate_path: Option<String>,
    cas_logout_path: Option<String>,
    cas_service_path: Option<String>,
    cas_srcsys: Option<String>,
    cas_tls_reject: Option<bool>,
    ldap_server_url: Option<String>,
    ldap_bind_dn_template: Option<String>,
    ldap_use_starttls: Option<bool>,
    ldap_tls_reject: Option<bool>,
    ldap_timeout_secs: Option<u64>,
    oauth2_client_id: Option<String>,
    oauth2_client_secret: Option<String>,
    oauth2_authorize_url: Option<String>,
    oauth2_token_url: Option<String>,
    oauth2_userinfo_url: Option<String>,
    oauth2_userinfo_username_field: Option<String>,
    oauth2_scope: Option<String>,
    oauth2_tls_reject: Option<bool>,
    oauth2_timeout_secs: Option<u64>,
}

/// Saving auth settings: enforce that enabling requires an admin password,
/// generate the signing secret on first enable, then persist and refresh the
/// in-memory projection so the next request sees the new policy.
async fn auth_put_settings(
    State(state): State<SharedState>,
    _user: CurrentUser,
    Json(patch): Json<AuthSettingsPatch>,
) -> Result<Json<AuthView>, ApiError> {
    let mut cfg = state.auth.read().await.clone();
    cfg.enabled = patch.enabled;
    if let Some(u) = patch.admin_user {
        let u = u.trim().to_string();
        if !u.is_empty() { cfg.admin_user = u; }
    }
    match patch.admin_password {
        Some(p) if p == "-" => {
            cfg.admin_salt.clear();
            cfg.admin_hash.clear();
        }
        Some(p) if !p.is_empty() => {
            cfg.admin_salt = auth::random_hex(16);
            cfg.admin_hash = auth::hash_password(&cfg.admin_salt, &p);
        }
        _ => {}
    }
    if let Some(m) = patch.user_mode { cfg.user_mode = m; }
    if let Some(t) = patch.session_ttl_secs {
        cfg.session_ttl_secs = t.clamp(300, 30 * 24 * 3600);
    }
    if let Some(v) = patch.cas_server_url { cfg.cas_server_url = v.trim().to_string(); }
    if let Some(v) = patch.cas_login_path { if !v.trim().is_empty() { cfg.cas_login_path = v; } }
    if let Some(v) = patch.cas_validate_path { if !v.trim().is_empty() { cfg.cas_validate_path = v; } }
    if let Some(v) = patch.cas_logout_path { if !v.trim().is_empty() { cfg.cas_logout_path = v; } }
    if let Some(v) = patch.cas_service_path { if !v.trim().is_empty() { cfg.cas_service_path = v; } }
    if let Some(v) = patch.cas_srcsys { cfg.cas_srcsys = v.trim().to_string(); }
    if let Some(v) = patch.cas_tls_reject { cfg.cas_tls_reject = v; }
    if let Some(v) = patch.ldap_server_url { cfg.ldap_server_url = v.trim().to_string(); }
    if let Some(v) = patch.ldap_bind_dn_template {
        let v = v.trim().to_string();
        if !v.is_empty() { cfg.ldap_bind_dn_template = v; }
    }
    if let Some(v) = patch.ldap_use_starttls { cfg.ldap_use_starttls = v; }
    if let Some(v) = patch.ldap_tls_reject { cfg.ldap_tls_reject = v; }
    if let Some(t) = patch.ldap_timeout_secs { cfg.ldap_timeout_secs = t.clamp(1, 30); }
    if let Some(v) = patch.oauth2_client_id { cfg.oauth2_client_id = v.trim().to_string(); }
    // "-" clears the secret; empty keeps the existing one.
    match patch.oauth2_client_secret {
        Some(ref v) if v.trim() == "-" => { cfg.oauth2_client_secret = String::new(); }
        Some(ref v) if !v.trim().is_empty() => { cfg.oauth2_client_secret = v.trim().to_string(); }
        _ => {}
    }
    if let Some(v) = patch.oauth2_authorize_url { cfg.oauth2_authorize_url = v.trim().to_string(); }
    if let Some(v) = patch.oauth2_token_url { cfg.oauth2_token_url = v.trim().to_string(); }
    if let Some(v) = patch.oauth2_userinfo_url { cfg.oauth2_userinfo_url = v.trim().to_string(); }
    if let Some(v) = patch.oauth2_userinfo_username_field {
        let v = v.trim().to_string();
        if !v.is_empty() { cfg.oauth2_userinfo_username_field = v; }
    }
    if let Some(v) = patch.oauth2_scope { cfg.oauth2_scope = v.trim().to_string(); }
    if let Some(v) = patch.oauth2_tls_reject { cfg.oauth2_tls_reject = v; }
    if let Some(t) = patch.oauth2_timeout_secs { cfg.oauth2_timeout_secs = t.clamp(1, 60); }

    // Opening login requires an admin password and a signing secret.
    if cfg.enabled {
        if !cfg.admin_configured() {
            return Err(ApiError::bad(anyhow!("启用登录前必须设置 admin 密码")));
        }
        // CAS 与 LDAP 互斥：user_mode 决定唯一生效的普通用户登录方式。
        match cfg.user_mode.as_str() {
            "cas" => {
                if !cfg.cas_configured() {
                    return Err(ApiError::bad(anyhow!("普通用户使用 CAS 登录，请先填写 CAS 服务器地址")));
                }
            }
            "ldap" => {
                if !cfg.ldap_configured() {
                    return Err(ApiError::bad(anyhow!(
                        "普通用户使用 LDAP 登录，请先填写 LDAP 服务器地址与绑定 DN 模板"
                    )));
                }
            }
            "oauth2" => {
                if !cfg.oauth2_configured() {
                    return Err(ApiError::bad(anyhow!(
                        "普通用户使用 OAuth2 登录，请先填写 client_id、client_secret、授权地址、令牌地址与用户信息地址"
                    )));
                }
            }
            other => {
                return Err(ApiError::bad(anyhow!(format!(
                    "不支持的普通用户登录模式：{other}（仅支持 cas / ldap / oauth2）"
                ))));
            }
        }
        if cfg.secret.is_empty() {
            cfg.secret = auth::random_hex(32);
        }
    }
    state.global.set_auth_config(&cfg)?;
    *state.auth.write().await = cfg.clone();
    Ok(Json(AuthView::from_config(&cfg, None)))
}

#[derive(Debug, Deserialize)]
struct LoginBody {
    username: String,
    password: String,
}

/// Sign-in: admin uses the local password (source=local), regular users
/// authenticate against LDAP when user_mode == "ldap" (source=ldap).
/// CAS and OAuth2 users do not hit this endpoint — they go through their
/// respective callback handlers instead.
async fn auth_login(
    State(state): State<SharedState>,
    Json(body): Json<LoginBody>,
) -> Result<Response, ApiError> {
    let cfg = state.auth.read().await.clone();
    if !cfg.enabled {
        return Err(ApiError::bad(anyhow!("未启用登录")));
    }
    let username = body.username.trim();
    let (role, source) = if username == cfg.admin_user {
        // Admin path: verify against the local HMAC-SHA256 hash.
        if !auth::verify_password(&cfg, &body.password) {
            return Err(ApiError::unauthorized("用户名或密码错误"));
        }
        ("admin", "local")
    } else if cfg.user_mode == "ldap" && cfg.ldap_configured() {
        // Regular-user LDAP path: perform a simple bind against the directory.
        match auth::ldap_verify(&cfg, username, &body.password).await {
            Ok(_) => ("user", "ldap"),
            Err(e) => {
                eprintln!("[AUTH-DBG] ldap login FAILED for {username}: {e}");
                return Err(ApiError::unauthorized(format!("LDAP 登录失败：{e}")));
            }
        }
    } else {
        return Err(ApiError::unauthorized("用户名或密码错误"));
    };
    let principal = Principal::new(username.to_string(), role, source, cfg.session_ttl_secs);
    let token = auth::issue_token(&cfg, &principal);
    Ok((
        StatusCode::OK,
        [(SET_COOKIE, auth::set_cookie(&cfg, &token))],
        Json(AuthView::from_config(&cfg, Some(&principal))),
    )
        .into_response())
}

async fn auth_logout(
    State(state): State<SharedState>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let cfg = state.auth.read().await.clone();
    if let Some(token) = auth::cookie_value(&headers, auth::AUTH_COOKIE) {
        let jti = {
            let rt = state.auth_runtime.lock().unwrap_or_else(|e| e.into_inner());
            auth::verify_token(&cfg, &rt, &token).map(|p| p.jti)
        };
        if let Some(jti) = jti {
            state
                .auth_runtime
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .revoke(&jti);
        }
    }
    Ok((
        StatusCode::OK,
        [(SET_COOKIE, auth::clear_cookie())],
        Json(json!({ "ok": true })),
    )
        .into_response())
}

/// Redirect the browser to the CAS server. The callback URL is derived from
/// the request Host so it matches `service` at validation time.
async fn auth_cas_login(
    State(state): State<SharedState>,
    Query(query): Query<RedirectQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let cfg = state.auth.read().await.clone();
    if !cfg.enabled || cfg.user_mode != "cas" || !cfg.cas_configured() {
        return Err(ApiError::bad(anyhow!("未配置 CAS 登录")));
    }
    let service = auth::service_url(&headers, &cfg);
    let mut cookies = vec![auth::set_redirect_cookie(
        &query.redirect.unwrap_or_default(),
    )];
    // If already signed in, skip the CAS round-trip.
    if let Some(token) = auth::cookie_value(&headers, auth::AUTH_COOKIE) {
        if auth::verify_token(&cfg, &state.auth_runtime.lock().unwrap(), &token).is_some() {
            let dest = auth::safe_redirect(auth::cookie_value(&headers, auth::REDIRECT_COOKIE));
            return Ok(redirect_with(&dest, cookies));
        }
    }
    let _ = &mut cookies;
    let login_url = cfg.cas_login_url(&service);
    eprintln!(
        "[AUTH-DBG] cas/login: redirecting to CAS, service={} url={}",
        service, login_url
    );
    Ok(redirect_with(&login_url, vec![]))
}

#[derive(Debug, Deserialize)]
struct RedirectQuery {
    redirect: Option<String>,
}

/// CAS callback: validate `ticket`, then mint a local signed cookie with the
/// CAS username as a regular (non-admin) user.
async fn auth_cas_callback(
    State(state): State<SharedState>,
    Query(query): Query<CasCallbackQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let cfg = state.auth.read().await.clone();
    if !cfg.enabled || !cfg.cas_configured() {
        return Err(ApiError::bad(anyhow!("未配置 CAS 登录")));
    }
    let ticket = query.ticket.ok_or_else(|| ApiError::bad(anyhow!("缺少 ticket")))?;
    let service = auth::service_url(&headers, &cfg);
    eprintln!(
        "[AUTH-DBG] callback: ticket={}... service={}",
        &ticket[..ticket.len().min(10)],
        service
    );
    let username = {
        // Short lock for the cache lookup — never hold the std MutexGuard
        // across the async CAS request below (that would make the future !Send).
        let cached = state
            .auth_runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cached_ticket(&ticket);
        match cached {
            Some(u) => {
                eprintln!("[AUTH-DBG] callback: ticket cache hit -> {}", u);
                u
            }
            None => {
                let u = match auth::cas_validate(&cfg, &service, &ticket).await {
                    Ok(u) => u,
                    Err(e) => {
                        eprintln!("[AUTH-DBG] callback: VALIDATE FAILED: {}", e);
                        return Err(ApiError::bad(anyhow!(e)));
                    }
                };
                eprintln!("[AUTH-DBG] callback: validate OK -> {}", u);
                state
                    .auth_runtime
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .cache_ticket(&ticket, &u);
                u
            }
        }
    };
    let principal = Principal::new(username, "user", "cas", cfg.session_ttl_secs);
    let token = auth::issue_token(&cfg, &principal);
    let dest = auth::safe_redirect(auth::cookie_value(&headers, auth::REDIRECT_COOKIE));
    eprintln!(
        "[AUTH-DBG] callback: minted token(len={}) for {}, redirect -> {}",
        token.len(),
        principal.username,
        dest
    );
    // NOTE: axum's `[(HeaderName, String); N]` IntoResponse uses HeaderMap::insert,
    // so two SET_COOKIE entries would overwrite each other and the auth cookie
    // would never reach the browser. `redirect_with` appends headers instead.
    let cookies = vec![
        auth::set_cookie(&cfg, &token),
        format!("{}=; Path=/; Max-Age=0", auth::REDIRECT_COOKIE),
    ];
    eprintln!(
        "[AUTH-DBG] callback: emitting {} Set-Cookie headers, auth cookie prefix={}...",
        cookies.len(),
        &cookies[0][..cookies[0].len().min(24)]
    );
    Ok(redirect_with(&dest, cookies))
}

#[derive(Debug, Deserialize)]
struct CasCallbackQuery {
    ticket: Option<String>,
}

/// Admin-only connectivity test: send a dummy ticket to `/validate`. A healthy
/// CAS returns `no\n\n`; reaching it at all means the URL is reachable.
async fn auth_cas_test(
    State(state): State<SharedState>,
    user: CurrentUser,
) -> Result<Json<Value>, ApiError> {
    if !user.0.is_admin() {
        return Err(ApiError::forbidden("仅管理员可执行此操作"));
    }
    let cfg = state.auth.read().await.clone();
    if !cfg.cas_configured() {
        return Err(ApiError::bad(anyhow!("请先填写 CAS 服务器地址")));
    }
    match auth::cas_validate(&cfg, "http://rcode-cas-test", "__rcode_test__").await {
        Ok(u) => Ok(Json(json!({ "ok": true, "note": format!("CAS 可连接（测试返回用户 {u}）") }))),
        Err(e) if e.contains("no") => Ok(Json(json!({ "ok": true, "note": "CAS 可连接" }))),
        Err(e) => Err(ApiError::bad(anyhow!("CAS 连接失败：{e}"))),
    }
}

/// Admin-only LDAP connectivity test: open a connection to the directory
/// (StartTLS is attempted when configured) and immediately unbind. No bind is
/// performed — we only prove the server is reachable on the wire.
async fn auth_ldap_test(
    State(state): State<SharedState>,
    user: CurrentUser,
) -> Result<Json<Value>, ApiError> {
    if !user.0.is_admin() {
        return Err(ApiError::forbidden("仅管理员可执行此操作"));
    }
    let cfg = state.auth.read().await.clone();
    if !cfg.ldap_configured() {
        return Err(ApiError::bad(anyhow!("请先填写 LDAP 服务器地址")));
    }
    let cfg2 = cfg.clone();
    let res = tokio::task::spawn_blocking(move || {
        let url = cfg2.ldap_server_url.trim().to_string();
        let timeout_secs = if cfg2.ldap_timeout_secs > 0 {
            cfg2.ldap_timeout_secs
        } else {
            5
        };
        let settings = ldap3::LdapConnSettings::new()
            .set_conn_timeout(std::time::Duration::from_secs(timeout_secs))
            .set_starttls(cfg2.ldap_use_starttls)
            .set_no_tls_verify(!cfg2.ldap_tls_reject);
        // Prove the server is reachable on the wire (and StartTLS, when
        // requested, applies cleanly); no bind is performed.
        let mut ldap = ldap3::LdapConn::with_settings(settings, &url)
            .map_err(|e| format!("连接 LDAP 失败：{e}"))?;
        let _ = ldap.unbind();
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| ApiError::bad(anyhow!("LDAP 任务失败：{e}")))?;
    match res {
        Ok(()) => Ok(Json(json!({ "ok": true, "note": "LDAP 可连接" }))),
        Err(e) => Err(ApiError::bad(anyhow!("LDAP 连接失败：{e}"))),
    }
}


/// Redirect the browser to the OAuth2 provider's authorization URL. A one-shot
/// CSRF `state` token is embedded and stored in the redirect cookie so the
/// callback can verify the round-trip (RFC 6749 §4.1.1 / RFC 6819 §4.4.2.1).
async fn auth_oauth2_login(
    State(state): State<SharedState>,
    Query(query): Query<RedirectQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let cfg = state.auth.read().await.clone();
    if !cfg.enabled || cfg.user_mode != "oauth2" || !cfg.oauth2_configured() {
        return Err(ApiError::bad(anyhow!("未配置 OAuth2 登录")));
    }
    // If already signed in, skip the OAuth2 round-trip.
    if let Some(token) = auth::cookie_value(&headers, auth::AUTH_COOKIE) {
        let rt = state.auth_runtime.lock().unwrap_or_else(|e| e.into_inner());
        if auth::verify_token(&cfg, &rt, &token).is_some() {
            let dest = auth::safe_redirect(auth::cookie_value(&headers, auth::REDIRECT_COOKIE));
            return Ok(redirect_with(&dest, vec![]));
        }
    }
    let redirect_uri = format!(
        "http://{}{}",
        headers
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("127.0.0.1:7878"),
        cfg.oauth2_service_path(),
    );
    // Use a UUID as the state token; it is echoed in the callback where it is
    // compared against the one stored in the redirect cookie.
    let state_token = uuid::Uuid::new_v4().simple().to_string();
    let authorize_url = cfg.oauth2_authorize_url(&redirect_uri, &state_token);
    // The redirect cookie carries "state=<token>|path=<dest>" so the callback
    // can validate the CSRF token and still redirect to the original
    // destination. Each field is percent-encoded independently so the '|'
    // delimiter is unambiguous and a '/' in the path survives the round-trip.
    let rd_value = format!(
        "state={state_token}|path={}",
        auth::urlencoding(&auth::safe_redirect(query.redirect.clone()))
    );
    // Bound to the OAuth2 callback path (mirrors the CAS flow binding its
    // redirect cookie to /api/auth/cas/callback) so the two SSO flows, which
    // share the REDIRECT_COOKIE name, can never read each other's value.
    let rd_cookie = format!(
        "{}={}; Path={}; HttpOnly; SameSite=Lax; Max-Age=600",
        auth::REDIRECT_COOKIE,
        rd_value,
        cfg.oauth2_service_path()
    );
    eprintln!(
        "[AUTH-DBG] oauth2/login: redirect_uri={} authorize_url={}",
        redirect_uri, authorize_url
    );
    Ok(redirect_with(&authorize_url, vec![rd_cookie]))
}

#[derive(Debug, Deserialize)]
struct OAuth2CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// OAuth2 callback: exchange the authorization `code` for an access token,
/// fetch the userinfo endpoint, then mint a local signed cookie with the
/// resolved username as a regular (non-admin) user.
async fn auth_oauth2_callback(
    State(state): State<SharedState>,
    Query(query): Query<OAuth2CallbackQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let cfg = state.auth.read().await.clone();
    if !cfg.enabled || !cfg.oauth2_configured() {
        return Err(ApiError::bad(anyhow!("未配置 OAuth2 登录")));
    }
    // The provider may redirect back with an error instead of a code.
    if let Some(err) = query.error {
        let desc = query.error_description.unwrap_or_default();
        eprintln!("[AUTH-DBG] oauth2/callback: provider error: {err} {desc}");
        return Err(ApiError::bad(anyhow!(format!("OAuth2 授权失败：{err} {desc}"))));
    }
    let code = query
        .code
        .ok_or_else(|| ApiError::bad(anyhow!("缺少 code 参数")))?;
    let state_param = query
        .state
        .ok_or_else(|| ApiError::bad(anyhow!("缺少 state 参数（CSRF 验证）")))?;

    // Read and parse the redirect cookie for CSRF validation.
    let rd_raw = auth::cookie_value(&headers, auth::REDIRECT_COOKIE).unwrap_or_default();
    let (expected_state, dest_path) = parse_oauth2_redirect_cookie(&rd_raw);
    if expected_state.is_empty() || !constant_time_eq(&expected_state, &state_param) {
        return Err(ApiError::bad(anyhow!("OAuth2 state 校验失败（可能的 CSRF 攻击）")));
    }

    let redirect_uri = format!(
        "http://{}{}",
        headers
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("127.0.0.1:7878"),
        cfg.oauth2_service_path(),
    );
    let username = auth::oauth2_exchange(&cfg, &redirect_uri, &code)
        .await
        .map_err(|e| {
            eprintln!("[AUTH-DBG] oauth2/callback: exchange FAILED: {e}");
            ApiError::bad(anyhow!(e))
        })?;
    eprintln!("[AUTH-DBG] oauth2/callback: exchange OK -> {username}");

    let principal = Principal::new(username, "user", "oauth2", cfg.session_ttl_secs);
    let token = auth::issue_token(&cfg, &principal);
    let dest = if dest_path.is_empty() { "/".to_string() } else { dest_path };
    let cookies = vec![
        auth::set_cookie(&cfg, &token),
        // Clear with the exact path the login set it on, or the browser keeps
        // the stale state token around for the next OAuth2 round-trip.
        format!(
            "{}=; Path={}; Max-Age=0",
            auth::REDIRECT_COOKIE,
            cfg.oauth2_service_path()
        ),
    ];
    Ok(redirect_with(&dest, cookies))
}

/// Parse the `state=<token>|path=<dest>` redirect cookie value, percent-decoding
/// each field (mirrors `auth::urlencoding`). Returns empty strings when the
/// cookie is missing or malformed. Never lets a decoded `path` escape same-origin
/// — `auth::safe_redirect` is applied again on the way out.
fn parse_oauth2_redirect_cookie(raw: &str) -> (String, String) {
    let percent_decode = |v: &str| -> String {
        let bytes = v.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let mut state = String::new();
    let mut path = String::new();
    // The '|' delimiter was never encoded, so split on it first.
    for seg in raw.split('|') {
        if let Some(v) = seg.strip_prefix("state=") {
            state = percent_decode(v);
        } else if let Some(v) = seg.strip_prefix("path=") {
            path = auth::safe_redirect(Some(percent_decode(v)));
        }
    }
    (state, path)
}

/// Constant-time string equality for CSRF state comparison.
fn constant_time_eq(a: &str, b: &str) -> bool {
    subtle::ConstantTimeEq::ct_eq(a.as_bytes(), b.as_bytes()).into()
}

/// Admin-only connectivity test: request a token with a dummy code to the
/// token endpoint. A reachable provider will respond with an error — we only
/// need to confirm the network round-trip succeeds.
async fn auth_oauth2_test(
    State(state): State<SharedState>,
    user: CurrentUser,
) -> Result<Json<Value>, ApiError> {
    if !user.0.is_admin() {
        return Err(ApiError::forbidden("仅管理员可执行此操作"));
    }
    let cfg = state.auth.read().await.clone();
    if !cfg.oauth2_configured() {
        return Err(ApiError::bad(anyhow!("请先填写 OAuth2 配置")));
    }
    // Send a dummy code so the provider responds (with an error we can
    // interpret as "reachable").
    let redirect_uri = format!("http://rcode-oauth2-test{}", cfg.oauth2_service_path());
    match auth::oauth2_exchange(&cfg, &redirect_uri, "__rcode_test__").await {
        Ok(_) => Ok(Json(json!({ "ok": true, "note": "OAuth2 端点可连接" }))),
        Err(e) if e.contains("invalid_grant") || e.contains("400") => {
            Ok(Json(json!({ "ok": true, "note": "OAuth2 端点可连接（测试 code 被拒绝，符合预期）" })))
        }
        Err(e) => Err(ApiError::bad(anyhow!(format!("OAuth2 连接失败：{e}")))),
    }
}

fn redirect_with(location: &str, cookies: Vec<String>) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::FOUND)
        .header(axum::http::header::LOCATION, location);
    for c in cookies {
        builder = builder.header(SET_COOKIE, c);
    }
    builder.body(axum::body::Body::empty()).unwrap_or_else(|_| StatusCode::FOUND.into_response())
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
    let assets: [&[u8]; 26] = [
        include_str!("../../web/index.html").as_bytes(),
        include_str!("../../web/core/app.js").as_bytes(),
        include_str!("../../web/core/core.js").as_bytes(),
        include_str!("../../web/core/login.js").as_bytes(),
        include_str!("../../web/render/markdown.js").as_bytes(),
        include_str!("../../web/render/transcript.js").as_bytes(),
        include_str!("../../web/feature/panels.js").as_bytes(),
        include_str!("../../web/feature/panels/timeline.js").as_bytes(),
        include_str!("../../web/feature/panels/files.js").as_bytes(),
        include_str!("../../web/feature/panels/capabilities.js").as_bytes(),
        include_str!("../../web/feature/panels/context.js").as_bytes(),
        include_str!("../../web/feature/panels/git.js").as_bytes(),
        include_str!("../../web/feature/panels/git-dialogs.js").as_bytes(),
        include_str!("../../web/feature/panels/bench.js").as_bytes(),
        include_str!("../../web/feature/sessions.js").as_bytes(),
        include_str!("../../web/feature/search.js").as_bytes(),
        include_str!("../../web/feature/settings.js").as_bytes(),
        include_str!("../../web/feature/settings/list.js").as_bytes(),
        include_str!("../../web/feature/settings/auth.js").as_bytes(),
        include_str!("../../web/feature/settings/capabilities.js").as_bytes(),
        include_str!("../../web/feature/settings/versions.js").as_bytes(),
        include_str!("../../web/feature/layout.js").as_bytes(),
        include_str!("../../web/feature/plugins.js").as_bytes(),
        include_str!("../../web/core/voice.js").as_bytes(),
        include_str!("../../web/tinyasr/worker.js").as_bytes(),
        include_str!("../../web/core/style.css").as_bytes(),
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
    Html(include_str!("../../web/index.html").replace("__ASSET_V__", asset_version()))
}

/// Serve the user-configured favicon from the `site_icon` KV value. The value
/// is a data URL (`data:image/png;base64,...`) when an image is uploaded, or a
/// short glyph (e.g. `r`) when none is set. We only serve the image form; a
/// plain glyph falls back to the default missing-icon 204.
async fn favicon_icon(State(state): State<SharedState>) -> Response {
    let kv = match state.global.config_map() {
        Ok(kv) => kv,
        Err(_) => return StatusCode::NO_CONTENT.into_response(),
    };
    let Some(raw) = kv.get("site_icon") else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Some(meta) = raw.strip_prefix("data:") else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Some((header, b64)) = meta.split_once(";base64,") else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Ok(bytes) = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let mime = header.to_string();
    ([
        (axum::http::header::CONTENT_TYPE, HeaderValue::from_str(&mime).unwrap_or(HeaderValue::from_static("image/x-icon"))),
        // No-store so a favicon change is picked up without a hard refresh.
        (CACHE_CONTROL, HeaderValue::from_static("no-store, max-age=0")),
    ], bytes)
        .into_response()
}

fn js_response(source: &'static str) -> Response {
    (
        [("content-type", "application/javascript; charset=utf-8")],
        source,
    )
        .into_response()
}

async fn app_js() -> Response {
    js_response(include_str!("../../web/core/app.js"))
}

async fn core_js() -> Response {
    js_response(include_str!("../../web/core/core.js"))
}

async fn login_js() -> Response {
    js_response(include_str!("../../web/core/login.js"))
}

async fn markdown_js() -> Response {
    js_response(include_str!("../../web/render/markdown.js"))
}

async fn transcript_js() -> Response {
    js_response(include_str!("../../web/render/transcript.js"))
}

async fn panels_js() -> Response {
    js_response(include_str!("../../web/feature/panels.js"))
}

async fn panels_timeline_js() -> Response {
    js_response(include_str!("../../web/feature/panels/timeline.js"))
}

async fn panels_files_js() -> Response {
    js_response(include_str!("../../web/feature/panels/files.js"))
}

async fn panels_capabilities_js() -> Response {
    js_response(include_str!("../../web/feature/panels/capabilities.js"))
}

async fn panels_context_js() -> Response {
    js_response(include_str!("../../web/feature/panels/context.js"))
}

async fn panels_git_js() -> Response {
    js_response(include_str!("../../web/feature/panels/git.js"))
}

async fn panels_git_dialogs_js() -> Response {
    js_response(include_str!("../../web/feature/panels/git-dialogs.js"))
}

async fn panels_bench_js() -> Response {
    js_response(include_str!("../../web/feature/panels/bench.js"))
}

async fn sessions_js() -> Response {
    js_response(include_str!("../../web/feature/sessions.js"))
}

async fn search_js() -> Response {
    js_response(include_str!("../../web/feature/search.js"))
}

async fn settings_js() -> Response {
    js_response(include_str!("../../web/feature/settings.js"))
}

async fn settings_list_js() -> Response {
    js_response(include_str!("../../web/feature/settings/list.js"))
}

async fn settings_auth_js() -> Response {
    js_response(include_str!("../../web/feature/settings/auth.js"))
}

async fn settings_capabilities_js() -> Response {
    js_response(include_str!("../../web/feature/settings/capabilities.js"))
}

async fn settings_versions_js() -> Response {
    js_response(include_str!("../../web/feature/settings/versions.js"))
}

async fn layout_js() -> Response {
    js_response(include_str!("../../web/feature/layout.js"))
}

async fn plugins_js() -> Response {
    js_response(include_str!("../../web/feature/plugins.js"))
}

async fn voice_js() -> Response {
    js_response(include_str!("../../web/core/voice.js"))
}

async fn tinyasr_worker_js() -> Response {
    js_response(include_str!("../../web/tinyasr/worker.js"))
}

/// Resolve the tinyasr checkout that supplies WASM binaries and Chinese models.
/// Order: RCODE_TINYASR_DIR → <rcode>/web/tinyasr → <rcode>/../tinyasr.
/// Serving from disk avoids baking ~40 MiB of binary assets into rcode.exe.
fn tinyasr_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(v) = std::env::var("RCODE_TINYASR_DIR") {
        if !v.trim().is_empty() {
            dirs.push(PathBuf::from(v));
        }
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    dirs.push(root.join("web").join("tinyasr"));
    dirs.push(root.join("..").join("tinyasr"));
    dirs
}

/// Serve tinyasr WASM / model binaries on demand; the allowlist keeps arbitrary
/// filesystem paths out of the handler.
async fn tinyasr_asset(Path(name): Path<String>) -> Response {
    let (subdir, content_type) = match name.as_str() {
        "tinyasr-relaxed.wasm" | "tinyasr.wasm" | "tinyasr-nosimd.wasm" => ("web", "application/wasm"),
        "silero_vad.onnx.gz" | "zh.tzf.gz" => ("models", "application/octet-stream"),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    for base in tinyasr_dirs() {
        if let Ok(bytes) = tokio::fs::read(base.join(subdir).join(&name)).await {
            let len = bytes.len();
            let content_length = HeaderValue::from_str(&len.to_string())
                .unwrap_or_else(|_| HeaderValue::from_static("0"));
            return (
                [
                    (CONTENT_TYPE, HeaderValue::from_static(content_type)),
                    (CONTENT_LENGTH, content_length),
                    (CACHE_CONTROL, HeaderValue::from_static("public, max-age=86400")),
                ],
                bytes,
            )
                .into_response();
        }
    }
    (
        StatusCode::NOT_FOUND,
        format!("tinyasr asset not found: {name}（可设置 RCODE_TINYASR_DIR 指向 tinyasr 仓库）"),
    )
        .into_response()
}

async fn app_css() -> Response {
    (
        [("content-type", "text/css; charset=utf-8")],
        include_str!("../../web/core/style.css"),
    )
        .into_response()
}

/// Vendored Mermaid library (UMD build), baked into the binary so diagram
/// rendering works fully offline with no runtime CDN dependency. Loaded on
/// demand by the client only when a ```mermaid block is present.
async fn mermaid_js() -> Response {
    (
        [("content-type", "application/javascript; charset=utf-8")],
        include_str!("../../web/vendor/mermaid.min.js"),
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

/// Apply ACP switches / legacy single-agent fields to the multi-agent config.
/// Used by `/api/config` (topbar switch) and by `/api/settings` when an older
/// client sends only `acp_command` / `acp_args`.
fn apply_acp_patch(
    cfg: &mut crate::protocol::AcpConfig,
    active_agent: Option<String>,
    enabled: Option<bool>,
    command: Option<String>,
    args: Option<Vec<String>>,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    if let Some(id) = active_agent {
        if !cfg.agents.iter().any(|a| a.id == id) {
            return Err(format!("未知的 ACP agent：{id}"));
        }
        cfg.active_agent = id;
    }
    if let Some(value) = enabled {
        cfg.enabled = value;
    }
    if command.is_some() || args.is_some() || timeout_secs.is_some() {
        let agent = cfg.active_mut().ok_or_else(|| "ACP agent 列表为空".to_string())?;
        if let Some(command) = command {
            agent.command = command.trim().to_string();
        }
        if let Some(args) = args {
            agent.args = args;
        }
        if let Some(secs) = timeout_secs {
            agent.timeout_secs = crate::protocol::clamp_acp_timeout_secs(secs);
        }
    }
    cfg.normalize();
    Ok(())
}

/// KV entries for the whole ACP config, including the mirrored legacy keys.
fn acp_kv_entries(cfg: &crate::protocol::AcpConfig) -> Result<Vec<(String, String)>, String> {
    let mut out = vec![
        (
            "acp_config".to_string(),
            serde_json::to_string(cfg).map_err(|e| e.to_string())?,
        ),
        ("acp_enabled".to_string(), cfg.enabled.to_string()),
    ];
    if let Some(active) = cfg.active() {
        out.push(("acp_command".to_string(), active.command.trim().to_string()));
        out.push((
            "acp_args".to_string(),
            serde_json::to_string(&active.args).unwrap_or_else(|_| "[]".to_string()),
        ));
        out.push((
            "acp_timeout_secs".to_string(),
            crate::protocol::clamp_acp_timeout_secs(active.timeout_secs).to_string(),
        ));
    }
    Ok(out)
}

async fn config_view(state: &SharedState, user: &Principal) -> Result<ConfigView, ApiError> {
    let cfg = state.effective_config_for(user).await?;
    let (admin_model_id, _) = state.global.active_ids()?;
    let (user_model_id, user_role_id) = state.global.user_default_ids()?;
    let regular = state.auth.read().await.enabled && !user.is_admin();
    let (active_model_id, active_role_id) = if regular {
        (user_model_id, user_role_id)
    } else {
        (admin_model_id, state.global.active_role_id()?)
    };
    let workspace = if regular {
        // Never leak the admin's active workspace path to a CAS user.
        state.workspace_for(user).await?.to_string_lossy().into_owned()
    } else {
        cfg.workspace.clone()
    };
    let mut view = ConfigView::from_config(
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
        active_role_id,
    );
    view.workspace = workspace;
    // Site branding lives in the global config KV, exposed to the topbar.
    let kv = state.global.config_map()?;
    view.site_title = kv
        .get("site_title")
        .filter(|v| !v.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| "rcode".to_string());
    view.site_icon = kv
        .get("site_icon")
        .filter(|v| !v.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| "r".to_string());
    Ok(view)
}

async fn get_config(
    State(state): State<SharedState>,
    user: CurrentUser,
) -> Result<Json<ConfigView>, ApiError> {
    Ok(Json(config_view(&state, &user.0).await?))
}

/// Legacy compatibility endpoint: only the misc KV settings are writable
/// here. Model / workspace profiles are managed via `/api/settings`.
async fn put_config(
    State(state): State<SharedState>,
    user: CurrentUser,
    Json(patch): Json<ConfigPatch>,
) -> Result<Json<ConfigView>, ApiError> {
    let tiered = patch.tiered_patch();
    if let Some(err) = apply_tiered_patch(&tiered, |key, value| {
        state.global.set_config(key, &value).map_err(|e| format!("{e:#}"))
    })
    .err()
    {
        return Err(ApiError::bad(anyhow!(err)));
    }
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
    if let Some(url) = patch.proxy_url {
        state.global.set_config("proxy_url", url.trim())?;
    }
    if let Some(url) = patch.https_proxy {
        state.global.set_config("https_proxy", url.trim())?;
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
    if let Some(tokens) = patch.max_tokens {
        state
            .global
            .set_config("max_tokens", &clamp_max_tokens(tokens).to_string())?;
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
    if let Some(value) = patch.subagent_enabled {
        state.global.set_config("subagent_enabled", &value.to_string())?;
    }
    if let Some(depth) = patch.subagent_max_depth {
        state.global.set_config(
            "subagent_max_depth",
            &crate::protocol::clamp_subagent_depth(depth).to_string(),
        )?;
    }
    if let Some(secs) = patch.subagent_timeout_secs {
        state.global.set_config(
            "subagent_timeout_secs",
            &crate::protocol::clamp_subagent_timeout_secs(secs).to_string(),
        )?;
    }
    if let Some(count) = patch.subagent_max_concurrency {
        state.global.set_config(
            "subagent_max_concurrency",
            &crate::protocol::clamp_subagent_concurrency(count).to_string(),
        )?;
    }
    if patch.acp_enabled.is_some()
        || patch.acp_command.is_some()
        || patch.acp_args.is_some()
        || patch.acp_timeout_secs.is_some()
        || patch.acp_active_agent.is_some()
    {
        let mut acp = state.global.settings_view()?.acp_config;
        apply_acp_patch(
            &mut acp,
            patch.acp_active_agent,
            patch.acp_enabled,
            patch.acp_command,
            patch.acp_args,
            patch.acp_timeout_secs,
        )
        .map_err(|e| ApiError::bad(anyhow!(e)))?;
        state.global.set_acp_config(&acp)?;
    }
    refresh_config(&state).await?;
    Ok(Json(config_view(&state, &user.0).await?))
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
    let tiered = patch.tiered_patch();
    let mut tiered_kv: Vec<(String, String)> = Vec::new();
    if let Some(err) = apply_tiered_patch(&tiered, |key, value| {
        tiered_kv.push((key.to_string(), value));
        Ok(())
    })
    .err()
    {
        return Err(ApiError::bad(anyhow!(err)));
    }
    let (current_model, current_workspace) = state.global.active_ids()?;
    let current_role = state.global.active_role_id()?;
    let (current_user_model, current_user_role) = state.global.user_default_ids()?;
    // A legacy client edits one prompt; when the role list is present it is
    // authoritative and the single-prompt field is ignored.
    let legacy_prompt = patch.system_prompt.take().filter(|_| patch.roles.is_none());
    let mut kv = HashMap::new();
    kv.extend(tiered_kv);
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
    kv.insert(
        "user_default_model_id".to_string(),
        patch
            .user_default_model_id
            .filter(|s| !s.is_empty())
            .unwrap_or(current_user_model),
    );
    kv.insert(
        "user_default_role_id".to_string(),
        patch
            .user_default_role_id
            .filter(|s| !s.is_empty())
            .unwrap_or(current_user_role),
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
    if let Some(tokens) = patch.max_tokens {
        kv.insert(
            "max_tokens".to_string(),
            clamp_max_tokens(tokens).to_string(),
        );
    }
    if let Some(url) = patch.proxy_url {
        kv.insert("proxy_url".to_string(), url.trim().to_string());
    }
    if let Some(url) = patch.https_proxy {
        kv.insert("https_proxy".to_string(), url.trim().to_string());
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
    if let Some(value) = patch.memory_enabled {
        kv.insert("memory_enabled".to_string(), value.to_string());
    }
    if let Some(value) = patch.subagent_enabled {
        kv.insert("subagent_enabled".to_string(), value.to_string());
    }
    if let Some(depth) = patch.subagent_max_depth {
        kv.insert(
            "subagent_max_depth".to_string(),
            crate::protocol::clamp_subagent_depth(depth).to_string(),
        );
    }
    if let Some(secs) = patch.subagent_timeout_secs {
        kv.insert(
            "subagent_timeout_secs".to_string(),
            crate::protocol::clamp_subagent_timeout_secs(secs).to_string(),
        );
    }
    if let Some(count) = patch.subagent_max_concurrency {
        kv.insert(
            "subagent_max_concurrency".to_string(),
            crate::protocol::clamp_subagent_concurrency(count).to_string(),
        );
    }
    // When `acp_config` is present it is authoritative: legacy `acp_*` fields
    // from a GET→PUT round-trip must not clobber the active profile.
    let acp = match patch.acp_config {
        Some(mut acp) => {
            if let Some(id) = patch.acp_active_agent {
                if !acp.agents.iter().any(|a| a.id == id) {
                    return Err(ApiError::bad(anyhow!("未知的 ACP agent：{id}")));
                }
                acp.active_agent = id;
            }
            acp.normalize();
            acp
        }
        None => {
            let mut acp = state
                .global
                .settings_view()
                .map(|v| v.acp_config)
                .unwrap_or_default();
            apply_acp_patch(
                &mut acp,
                patch.acp_active_agent,
                patch.acp_enabled,
                patch.acp_command,
                patch.acp_args,
                patch.acp_timeout_secs,
            )
            .map_err(|e| ApiError::bad(anyhow!(e)))?;
            acp
        }
    };
    for (key, value) in acp_kv_entries(&acp).map_err(|e| ApiError::bad(anyhow!(e)))? {
        kv.insert(key, value);
    }
    if let Some(embedding) = patch.embedding {
        match serde_json::to_string(&embedding) {
            Ok(s) => kv.insert("embedding_config".to_string(), s),
            Err(e) => return Err(ApiError::bad(e)),
        };
    }
    if let Some(title) = patch.site_title {
        kv.insert("site_title".to_string(), title.trim().to_string());
    }
    if let Some(icon) = patch.site_icon {
        kv.insert("site_icon".to_string(), icon.trim().to_string());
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
    // User defaults may point at a model/role removed in this same submit.
    state.global.normalize_user_defaults()?;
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
                            state.global.clone(),
                            meta,
                            state.config.clone(),
                            state.auto_approve.clone(),
                            state.limiter.clone(),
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
async fn reset_roles(
    State(state): State<SharedState>,
    user: CurrentUser,
) -> Result<Json<ConfigView>, ApiError> {
    state.global.restore_builtin_roles()?;
    state.global.normalize_user_defaults()?;
    refresh_config(&state).await?;
    Ok(Json(config_view(&state, &user.0).await?))
}

// ---------------------------------------------------------------------------
// agent capabilities: .agents/skills + .agents/mcp.json
// ---------------------------------------------------------------------------

/// Read-only discovery report. Deliberately does NOT connect to MCP servers:
/// the panel must stay fast and must never spawn user-configured processes
/// just because someone opened a tab.
// ---------------------------------------------------------------------------
// frontend plugins (data-only JS/CSS bundles, no native code)
// ---------------------------------------------------------------------------

/// Manifest of every discovered plugin plus the roots that were scanned. The
/// browser uses this to inject each plugin's CSS/JS and to know which tool
/// names each `tool-call-render` plugin wants to render.
async fn get_plugins(State(state): State<SharedState>) -> Json<Value> {
    Json(state.plugins.view())
}

#[derive(Debug, Deserialize)]
struct PluginAssetQuery {
    name: String,
    path: String,
}

/// Serve one JS/CSS file declared by a plugin. The path is matched against the
/// manifest's pre-validated asset list, so `..` / absolute paths can never be
/// requested here. `no-store` (applied router-wide) plus the `v=` hash keep it
/// fresh after a plugin edit + restart.
async fn get_plugin_asset(
    State(state): State<SharedState>,
    Query(query): Query<PluginAssetQuery>,
) -> Result<Response, ApiError> {
    let plugin = state
        .plugins
        .find(&query.name)
        .ok_or_else(|| ApiError::bad(anyhow!("未知插件 {}", query.name)))?;
    let (bytes, content_type) = crate::plugins::asset_bytes(
        plugin,
        &query.path,
        crate::plugins::max_asset_bytes(),
    )?;
    Ok((
        [(CONTENT_TYPE, HeaderValue::from_static(content_type))],
        bytes,
    )
        .into_response())
}

async fn get_agents(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    // A missing workspace DB is not fatal to the read-only panel: fall back to
    // the file-based picture rather than blanking the whole capabilities view.
    let (ws_mcp, ws_skills) = match state.workspace_db_for(&user.0).await {
        Ok((_, db)) => (
            db.ws_mcp_list().unwrap_or_default(),
            db.ws_skill_list().unwrap_or_default(),
        ),
        Err(_) => (Vec::new(), Vec::new()),
    };
    // Managed (config.sqlite) MCP servers this identity may see. The panel's
    // static report only covers `.agents` files, so these DB rows would never
    // show a card at all — merge them in, mirroring what the Agent actually
    // loads in `resolve_managed_capabilities` (ws-db first, then global).
    let enforced_global = state.auth.read().await.enabled;
    let is_admin_global = !enforced_global || user.0.is_admin();
    let allowed_global = state
        .global
        .grants_for_user(&user.0.username, "mcp")
        .unwrap_or_default();
    let global_mcp: Vec<_> = state
        .global
        .mcp_list()
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            m.enabled && (is_admin_global || allowed_global.iter().any(|id| id == &m.id))
        })
        .collect();
    // Managed (config.sqlite) skills this identity may see: admins / auth-off
    // see every enabled one, regular users only those granted. Workspace-DB
    // skills apply to every session in that workspace, so they are always
    // merged in — mirroring what the Agent actually loads.
    let mut visible_skills = visible_managed_skills(&state, &user.0).await;
    for entry in ws_skills.iter().filter(|e| e.enabled) {
        let dir = PathBuf::from(&entry.dir);
        visible_skills.push(crate::skills::Skill {
            name: entry.name.clone(),
            description: entry.description.clone(),
            body: entry.body.clone(),
            dir: dir.clone(),
            file: dir.join("SKILL.md"),
            source: "ws-db",
        });
    }
    let enforced = state.auth.read().await.enabled;
    let is_admin = !enforced || user.0.is_admin();
    let mut report = crate::capabilities::report(&workspace, &visible_skills);

    // Annotate workspace-DB cards with their version so the skills/MCP cards
    // can show "工作区数据库 · vN" after an item is converted from a card.
    if let Some(list) = report.get_mut("skills").and_then(Value::as_array_mut) {
        for card in list.iter_mut() {
            if let Some(entry) = ws_skills
                .iter()
                .find(|e| e.name == card.get("name").and_then(Value::as_str).unwrap_or_default())
            {
                card["source"] = json!("ws-db");
                if is_admin {
                    card["id"] = json!(entry.id);
                    card["version"] = json!(entry.active_version);
                }
            }
        }
        // Disabled rows are not merged into the catalogue; append them so the
        // panel still shows them as "已禁用" rather than hiding their existence.
        for entry in ws_skills.iter().filter(|e| !e.enabled) {
            if list.iter().any(|c| {
                c.get("name").and_then(Value::as_str) == Some(entry.name.as_str())
            }) {
                continue;
            }
            let mut card = json!({
                "name": entry.name,
                "description": entry.description,
                "source": "ws-db",
                "path": entry.dir,
                "disabled": true,
            });
            if is_admin {
                card["id"] = json!(entry.id);
                card["version"] = json!(entry.active_version);
            }
            list.push(card);
        }
    }

    // Workspace-DB servers shadow same-named `.agents` ones. Drop the file card
    // before appending the DB row so the admin sees one authoritative card.
    if let Some(list) = report.get_mut("mcp_servers").and_then(Value::as_array_mut) {
        list.retain(|card| {
            let name = card.get("name").and_then(Value::as_str).unwrap_or_default();
            !ws_mcp.iter().any(|e| e.name == name)
        });
        for entry in &ws_mcp {
            let transport = if entry.config.get("url").and_then(Value::as_str).is_some() {
                "HTTP"
            } else if entry.config.get("command").and_then(Value::as_str).is_some() {
                "STDIO"
            } else {
                "?"
            };
            let mut card = json!({
                "name": entry.name,
                "source": "ws-db",
                "transport": transport,
                "disabled": !entry.enabled,
                "enabled": entry.enabled,
            });
            if is_admin {
                card["id"] = json!(entry.id);
                card["version"] = json!(entry.active_version);
            }
            list.push(card);
        }
        // Global registry rows that no ws-db entry shadows. ws-db already won
        // the name collision above (same precedence the Agent uses at load).
        for entry in &global_mcp {
            if ws_mcp.iter().any(|e| e.name == entry.name) {
                continue;
            }
            let transport = if entry.config.get("url").and_then(Value::as_str).is_some() {
                "HTTP"
            } else if entry.config.get("command").and_then(Value::as_str).is_some() {
                "STDIO"
            } else {
                "?"
            };
            let mut card = json!({
                "name": entry.name,
                "source": "managed",
                "transport": transport,
                "disabled": !entry.enabled,
                "enabled": entry.enabled,
            });
            if is_admin {
                card["id"] = json!(entry.id);
                card["version"] = json!(entry.active_version);
            }
            list.push(card);
        }
    }

    // Filter the report for regular users: only the managed MCP servers they've
    // been granted show up (managed skills were already scoped above).
    filter_report_for_user(&state, &user.0, &mut report).await;
    // Management payload is admin-only; regular users never see ids/flags.
    if is_admin {
        report["workspace_capabilities"] = json!({
            "mcp": ws_mcp.iter().map(workspace_cap_view).collect::<Vec<_>>(),
            "skills": ws_skills.iter().map(workspace_skill_view).collect::<Vec<_>>(),
        });
    }
    Ok(Json(report))
}

/// Managed skills visible to this identity. Admin (or auth-off) sees every
/// enabled skill; a regular user only those they've been granted.
async fn visible_managed_skills(state: &SharedState, user: &Principal) -> Vec<crate::skills::Skill> {
    let enforced = state.auth.read().await.enabled;
    let is_admin = !enforced || user.is_admin();
    let allowed_skill = state.global.grants_for_user(&user.username, "skill").unwrap_or_default();
    let mut out: Vec<crate::skills::Skill> = Vec::new();
    for entry in state.global.skills_list().unwrap_or_default() {
        if !entry.enabled || (!is_admin && !allowed_skill.iter().any(|id| id == &entry.id)) {
            continue;
        }
        if let Ok(Some(body)) = state.global.skill_version_body(&entry.id, entry.active_version) {
            let path = std::path::PathBuf::from(&entry.path);
            out.push(crate::skills::Skill {
                name: entry.name.clone(),
                description: entry.description.clone(),
                body,
                dir: path.clone(),
                file: path.join("SKILL.md"),
                source: "managed",
            });
        }
    }
    out
}

/// Regular users only see the `.agents` file entries (those are not
/// authorisable per the product rule) plus the admin-panel MCP servers and
/// skills they've been granted. The admin always sees the full picture.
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
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("缺少 name 参数"))?
        .to_string();
    let (workspace, db) = state.workspace_db_for(&user.0).await?;
    let ws_entries = db.ws_mcp_list().unwrap_or_default();
    if ws_entries.iter().any(|e| e.name == name && !e.enabled) {
        return Err(ApiError::bad(anyhow!("MCP `{name}` 已禁用，启用后再试")));
    }
    // Reuse the same merge as an Agent build: workspace DB first, then the
    // global registry entries this identity is allowed to use.
    let mut managed: Vec<crate::protocol::McpEntry> = ws_entries
        .into_iter()
        .filter(|e| e.enabled)
        .map(|e| crate::protocol::McpEntry {
            id: e.id,
            name: e.name,
            config: e.config,
            source: "ws-db".to_string(),
            enabled: true,
            active_version: e.active_version,
            updated_at: e.updated_at,
        })
        .collect();
    let enforced = state.auth.read().await.enabled;
    let is_admin = !enforced || user.0.is_admin();
    let allowed = state
        .global
        .grants_for_user(&user.0.username, "mcp")
        .unwrap_or_default();
    managed.extend(
        state
            .global
            .mcp_list()
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.enabled && (is_admin || allowed.iter().any(|id| id == &m.id))),
    );
    let cfg = state.config.read().await.clone();
    let timeout = Duration::from_secs(cfg.connect_timeout_secs.max(60));
    let tools = crate::mcp::list_server_tools(&workspace, &name, &managed, timeout)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(Json(json!({ "name": name, "tools": tools })))
}

async fn filter_report_for_user(state: &SharedState, user: &Principal, report: &mut Value) {
    let enforced = state.auth.read().await.enabled;
    if !enforced || user.is_admin() {
        return;
    }
    let allowed_mcp = state
        .global
        .grants_for_user(&user.username, "mcp")
        .unwrap_or_default();
    let allowed_skill = state
        .global
        .grants_for_user(&user.username, "skill")
        .unwrap_or_default();
    let global_mcp = state.global.mcp_list().unwrap_or_default();
    let global_skills = state.global.skills_list().unwrap_or_default();
    if let Some(list) = report.get_mut("mcp_servers").and_then(Value::as_array_mut) {
        list.retain(|v| {
            // `.agents` file entries (user home / workspace) are not
            // authorisable — they stay visible to every identity, including
            // regular users. Only admin-panel (managed) entries are gated by
            // grants. Without this branch the filter drops every file-based
            // server, hiding mcp.json tools (e.g. ~/.agents/mcp.json) from
            // non-admin users in the capabilities panel.
            let source = v.get("source").and_then(Value::as_str).unwrap_or_default();
            if source == "user" || source == "workspace" || source == "ws-db" {
                return true;
            }
            let name = v.get("name").and_then(Value::as_str).unwrap_or_default();
            global_mcp
                .iter()
                .any(|m| m.enabled && m.name == name && allowed_mcp.iter().any(|id| id == &m.id))
        });
    }
    if let Some(list) = report.get_mut("skills").and_then(Value::as_array_mut) {
        // Keep workspace/user `.agents` skills visible (the rule explicitly
        // excludes those from authorisation), hide any that collide with an
        // unauthorised managed skill by name.
        list.retain(|v| {
            let name = v.get("name").and_then(Value::as_str).unwrap_or_default();
            !global_skills.iter().any(|s| {
                s.name == name && !allowed_skill.iter().any(|id| id == &s.id)
            })
        });
    }
}

// ---------------------------------------------------------------------------
// managed capabilities (config.sqlite `mcp` + `skills` tables)
// ---------------------------------------------------------------------------

/// The stored config with secrets masked. `env`/`headers` values become
/// `"-keep"` so the browser resends them unchanged; an explicit `"-clear"` in
/// the incoming payload drops the secret.
fn redact_mcp_config(config: &Value) -> Value {
    let mut out = config.clone();
    if let Some(obj) = out.as_object_mut() {
        for key in ["env", "headers"] {
            if let Some(Value::Object(map)) = obj.get_mut(key) {
                for (_, value) in map.iter_mut() {
                    if let Some(s) = value.as_str() {
                        if !s.trim().is_empty() {
                            *value = Value::String("-keep".to_string());
                        }
                    }
                }
            }
        }
    }
    out
}

async fn list_managed_mcp(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let list = state.global.mcp_list()?;
    let items: Vec<Value> = list
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "name": m.name,
                "config": redact_mcp_config(&m.config),
                "enabled": m.enabled,
                "active_version": m.active_version,
                "updated_at": m.updated_at,
            })
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

async fn upsert_managed_mcp(
    State(state): State<SharedState>,
    user: CurrentUser,
    Json(body): Json<McpUpsertBody>,
) -> Result<Json<Value>, ApiError> {
    if body.name.trim().is_empty() {
        return Err(ApiError::bad(anyhow!("MCP 名称不能为空")));
    }
    // `"-clear"` in any env/headers slot drops the secret entirely.
    let mut config = body.config.clone();
    if let Some(obj) = config.as_object_mut() {
        for key in ["env", "headers"] {
            if let Some(Value::Object(map)) = obj.get_mut(key) {
                let to_clear: Vec<String> = map
                    .iter()
                    .filter(|(_, v)| v.as_str() == Some("-clear"))
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in to_clear {
                    map.remove(&k);
                }
            }
        }
    }
    let id = state
        .global
        .mcp_upsert(
            body.id.clone(),
            &body.name,
            &config,
            body.enabled,
            &body.note,
            &user.0.username,
        )?;
    // Any change to the managed set invalidates every cached Agent so the next
    // prompt picks up the new tool list (invariant 5).
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        session.invalidate().await;
    }
    Ok(Json(json!({ "ok": true, "id": id })))
}

async fn delete_managed_mcp(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.global.mcp_delete(&id)?;
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        session.invalidate().await;
    }
    Ok(Json(json!({ "ok": true })))
}

async fn list_mcp_versions(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let versions = state.global.mcp_versions(&id)?;
    Ok(Json(json!({ "versions": versions })))
}

async fn get_mcp_version(
    State(state): State<SharedState>,
    Path((id, version)): Path<(String, i64)>,
) -> Result<Json<Value>, ApiError> {
    let config = state
        .global
        .mcp_version_config(&id, version)?
        .ok_or_else(|| ApiError::bad(anyhow!("版本 {version} 不存在")))?;
    Ok(Json(json!({
        "version": version,
        "config": redact_mcp_config(&config),
    })))
}

async fn rollback_managed_mcp(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    user: CurrentUser,
    Json(body): Json<RollbackBody>,
) -> Result<Json<Value>, ApiError> {
    state.global.mcp_rollback(&id, body.version, &user.0.username)?;
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        session.invalidate().await;
    }
    Ok(Json(json!({ "ok": true })))
}

/// Build the on-disk-facing `Skill` struct from a stored snapshot.
fn skill_from_entry(
    entry: &crate::protocol::SkillEntry,
    body: String,
) -> crate::skills::Skill {
    let path = PathBuf::from(&entry.path);
    crate::skills::Skill {
        name: entry.name.clone(),
        description: entry.description.clone(),
        body,
        dir: path.clone(),
        file: path.join("SKILL.md"),
        source: "managed",
    }
}

async fn list_managed_skills(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let list = state.global.skills_list()?;
    let items: Vec<Value> = list
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "name": s.name,
                "path": s.path,
                "description": s.description,
                "enabled": s.enabled,
                "active_version": s.active_version,
                "updated_at": s.updated_at,
            })
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

async fn upsert_managed_skill(
    State(state): State<SharedState>,
    user: CurrentUser,
    Json(body): Json<SkillUpsertBody>,
) -> Result<Json<Value>, ApiError> {
    if body.name.trim().is_empty() {
        return Err(ApiError::bad(anyhow!("技能名称不能为空")));
    }
    // Authoritative import: explicit body override wins, otherwise read the
    // real `SKILL.md` at `path` and parse its frontmatter so the stored
    // name/description/body reflect the actual file — import lands the true
    // content in SQLite in one shot (no placeholder row, effective immediately).
    let path = PathBuf::from(&body.path);
    let skill_md = path.join("SKILL.md");
    let text = match body.body.clone() {
        Some(b) => b,
        None => std::fs::read_to_string(&skill_md)
            .map_err(|err| anyhow!("读取 {skill_md:?} 失败：{err}"))?,
    };
    let parsed = crate::skills::parse_skill(&skill_md, &path, &body.name, "managed");
    let name = parsed.as_ref().map(|s| s.name.clone()).unwrap_or_else(|| body.name.clone());
    let description = parsed
        .as_ref()
        .map(|s| s.description.clone())
        .or_else(|| body.description.clone().filter(|d| !d.trim().is_empty()))
        .unwrap_or_default();
    let body_text = parsed.as_ref().map(|s| s.body.clone()).unwrap_or(text);
    let id = state.global.skill_upsert(
        body.id.clone(),
        &name,
        &body.path,
        &description,
        &body_text,
        body.enabled,
        &body.note,
        &user.0.username,
    )?;
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        session.invalidate().await;
    }
    Ok(Json(json!({ "ok": true, "id": id })))
}

async fn delete_managed_skill(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.global.skill_delete(&id)?;
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        session.invalidate().await;
    }
    Ok(Json(json!({ "ok": true })))
}

async fn list_skill_versions(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let versions = state.global.skill_versions(&id)?;
    Ok(Json(json!({ "versions": versions })))
}

async fn get_skill_version(
    State(state): State<SharedState>,
    Path((id, version)): Path<(String, i64)>,
) -> Result<Json<Value>, ApiError> {
    let body = state
        .global
        .skill_version_body(&id, version)?
        .ok_or_else(|| ApiError::bad(anyhow!("版本 {version} 不存在")))?;
    Ok(Json(json!({ "version": version, "body": body })))
}

async fn rollback_managed_skill(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    user: CurrentUser,
    Json(body): Json<RollbackBody>,
) -> Result<Json<Value>, ApiError> {
    state.global.skill_rollback(&id, body.version, &user.0.username)?;
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        session.invalidate().await;
    }
    Ok(Json(json!({ "ok": true })))
}

async fn list_grants(State(state): State<SharedState>) -> Result<Json<Value>, ApiError> {
    let all = state.global.grants_all()?;
    let rows: Vec<Value> = all
        .into_iter()
        .map(|(username, kind, cap_id)| json!({ "username": username, "kind": kind, "cap_id": cap_id }))
        .collect();
    Ok(Json(json!({ "grants": rows })))
}

async fn set_grant(
    State(state): State<SharedState>,
    Json(body): Json<GrantBody>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(body.kind.as_str(), "mcp" | "skill") {
        return Err(ApiError::bad(anyhow!("kind 必须是 mcp 或 skill")));
    }
    if body.username.trim().is_empty() {
        return Err(ApiError::bad(anyhow!("username 不能为空")));
    }
    state.global.grant_set(&body.username, &body.kind, &body.cap_id, body.allowed)?;
    // Grant changes affect who sees what at the next session start.
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        session.invalidate().await;
    }
    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------------------
// workspace-scoped capabilities (workspace.sqlite `mcp` / `skills`)
// ---------------------------------------------------------------------------

/// Drop cached Agents belonging to one workspace only. Agents in other
/// workspaces keep their tool set (invariant 18: a session is pinned to the
/// workspace it was created in).
async fn invalidate_workspace_sessions(state: &SharedState, workspace: &std::path::Path) {
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        if session.workspace_path == workspace {
            session.invalidate().await;
        }
    }
}

fn workspace_cap_view(entry: &crate::protocol::WorkspaceMcpEntry) -> Value {
    json!({
        "id": entry.id,
        "name": entry.name,
        "config": redact_mcp_config(&entry.config),
        "enabled": entry.enabled,
        "active_version": entry.active_version,
        "source": entry.source,
        "updated_at": entry.updated_at,
    })
}

fn workspace_skill_view(entry: &crate::protocol::WorkspaceSkillEntry) -> Value {
    json!({
        "id": entry.id,
        "name": entry.name,
        "description": entry.description,
        "dir": entry.dir,
        "enabled": entry.enabled,
        "active_version": entry.active_version,
        "source": entry.source,
        "updated_at": entry.updated_at,
    })
}

async fn list_workspace_mcp(
    State(state): State<SharedState>,
    user: CurrentUser,
) -> Result<Json<Value>, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let items: Vec<Value> = db.ws_mcp_list()?.iter().map(workspace_cap_view).collect();
    Ok(Json(json!({ "items": items })))
}

async fn list_workspace_skills(
    State(state): State<SharedState>,
    user: CurrentUser,
) -> Result<Json<Value>, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let items: Vec<Value> = db.ws_skill_list()?.iter().map(workspace_skill_view).collect();
    Ok(Json(json!({ "items": items })))
}

async fn toggle_workspace_capability(
    State(state): State<SharedState>,
    user: CurrentUser,
    Json(body): Json<CapabilityToggleBody>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(body.kind.as_str(), "mcp" | "skills") {
        return Err(ApiError::bad(anyhow!("kind 必须是 mcp 或 skills")));
    }
    let (workspace, db) = state.workspace_db_for(&user.0).await?;
    let changed = if body.kind == "mcp" {
        db.ws_mcp_set_enabled(&body.id, body.enabled)?
    } else {
        db.ws_skill_set_enabled(&body.id, body.enabled)?
    };
    if !changed {
        return Err(ApiError::bad(anyhow!("工作区能力 {} 不存在", body.id)));
    }
    invalidate_workspace_sessions(&state, &workspace).await;
    Ok(Json(json!({ "ok": true })))
}

async fn delete_workspace_capability(
    State(state): State<SharedState>,
    user: CurrentUser,
    Path((kind, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(kind.as_str(), "mcp" | "skills") {
        return Err(ApiError::bad(anyhow!("kind 必须是 mcp 或 skills")));
    }
    let (workspace, db) = state.workspace_db_for(&user.0).await?;
    let changed = if kind == "mcp" {
        db.ws_mcp_delete(&id)?
    } else {
        db.ws_skill_delete(&id)?
    };
    if !changed {
        return Err(ApiError::bad(anyhow!("工作区能力 {id} 不存在")));
    }
    invalidate_workspace_sessions(&state, &workspace).await;
    Ok(Json(json!({ "ok": true })))
}

/// The DB owns the runtime on/off state via its `enabled` column, so a `disabled`
/// flag copied from `.agents/mcp.json` would pin the server off forever.
fn mcp_config_for_db(config: &Value) -> Value {
    let mut out = config.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.remove("disabled");
    }
    out
}

/// After a server is moved into the workspace DB, delete it from every
/// `.agents/mcp.json` root. Keeping the file copy would leave a second source
/// of truth (and its stale `disabled` flag) alongside the versioned row.
fn remove_mcp_definition(workspace: &std::path::Path, name: &str) -> anyhow::Result<()> {
    for (root, _kind) in crate::skills::roots(workspace) {
        let path = root.join("mcp.json");
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Ok(mut doc) = serde_json::from_str::<Value>(&text) else { continue };
        let mut changed = false;
        if let Some(obj) = doc.as_object_mut() {
            if let Some(servers) = obj.get_mut("mcpServers").and_then(Value::as_object_mut) {
                changed = servers.remove(name).is_some();
            } else {
                changed = obj.remove(name).is_some();
            }
        }
        if changed {
            let pretty = serde_json::to_string_pretty(&doc)?;
            std::fs::write(&path, pretty)
                .map_err(|err| anyhow!("写回 {} 失败：{err}", path.display()))?;
        }
    }
    Ok(())
}

/// Skill names come from frontmatter; keep them to one safe path component
/// when used as a directory name under `.rcode/capabilities/skills`.
fn safe_skill_dir_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c.is_alphabetic() {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "skill".to_string()
    } else {
        cleaned
    }
}

/// Copy a skill's bundled files next to its DB row. `load_skill` lists files
/// from `Skill.dir`, so before removing the `.agents/skills` source we need an
/// owned copy (same limits as `skills::bundled_files`: depth 2, 40 files,
/// 256 KiB each, skipping .git / node_modules / target).
fn stage_skill_bundle(skill: &crate::skills::Skill, target: &std::path::Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(target)
        .map_err(|err| anyhow!("创建 {} 失败：{err}", target.display()))?;
    let bare_md = skill.file.file_name().map(|n| n != "SKILL.md").unwrap_or(true);
    if bare_md {
        // `<name>.md` skills have no bundle: their `dir` is the skills root.
        std::fs::copy(&skill.file, target.join("SKILL.md"))
            .map_err(|err| anyhow!("复制 {} 失败：{err}", skill.file.display()))?;
        return Ok(());
    }
    let mut copied = 0usize;
    for entry in walkdir::WalkDir::new(&skill.dir)
        .max_depth(2)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(name.as_ref(), ".git" | "node_modules" | "target")
        })
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        if copied >= 40 {
            break;
        }
        let Ok(rel) = entry.path().strip_prefix(&skill.dir) else { continue };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > 256 * 1024 {
            continue;
        }
        let dest = target.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| anyhow!("创建 {} 失败：{err}", parent.display()))?;
        }
        std::fs::copy(entry.path(), &dest)
            .map_err(|err| anyhow!("复制 {} 失败：{err}", entry.path().display()))?;
        copied += 1;
    }
    Ok(())
}

/// Remove one skill definition from every `.agents/skills` root after it has
/// been staged into `.rcode` and recorded in the workspace DB.
fn remove_skill_definition(
    workspace: &std::path::Path,
    name: &str,
    source: Option<&crate::skills::Skill>,
) -> anyhow::Result<()> {
    let dir_name = safe_skill_dir_name(name);
    if !dir_name.contains("..") && !dir_name.contains('/') && !dir_name.contains('\\') {
        for (root, _kind) in crate::skills::roots(workspace) {
            let base = root.join("skills");
            let dir = base.join(&dir_name);
            if dir.is_dir() {
                std::fs::remove_dir_all(&dir)
                    .map_err(|err| anyhow!("删除 {} 失败：{err}", dir.display()))?;
            }
            let bare = base.join(format!("{dir_name}.md"));
            if bare.is_file() {
                std::fs::remove_file(&bare)
                    .map_err(|err| anyhow!("删除 {} 失败：{err}", bare.display()))?;
            }
        }
    }
    // Frontmatter `name` need not match the folder / bare file name. Remove
    // the exact source too, but only when it really sits under a skills root.
    if let Some(skill) = source {
        let is_dir_skill = skill.file.file_name().map(|n| n == "SKILL.md").unwrap_or(false);
        let target = if is_dir_skill { &skill.dir } else { &skill.file };
        for (root, _kind) in crate::skills::roots(workspace) {
            let base = root.join("skills");
            let Ok(rel) = target.strip_prefix(&base) else { continue };
            if rel.as_os_str().is_empty() || rel.to_string_lossy().contains("..") {
                continue;
            }
            let path = base.join(rel);
            if path.is_dir() {
                std::fs::remove_dir_all(&path)
                    .map_err(|err| anyhow!("删除 {} 失败：{err}", path.display()))?;
            } else if path.is_file() {
                std::fs::remove_file(&path)
                    .map_err(|err| anyhow!("删除 {} 失败：{err}", path.display()))?;
            }
        }
    }
    Ok(())
}

/// Copy the workspace's own `.agents` definitions into the workspace DB.
/// Missing files are a normal no-op; malformed entries are reported and the
/// rest still import (discovery failures must not block, invariant 24).
async fn import_workspace_capabilities(
    State(state): State<SharedState>,
    user: CurrentUser,
    Json(body): Json<CapabilityImportBody>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(body.kind.as_str(), "mcp" | "skills") {
        return Err(ApiError::bad(anyhow!("kind 必须是 mcp 或 skills")));
    }
    let (workspace, db) = state.workspace_db_for(&user.0).await?;
    let mut added = 0usize;
    let mut skipped = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let mut converted_mcp: Vec<String> = Vec::new();
    let mut converted_skills: Vec<(String, crate::skills::Skill)> = Vec::new();

    if body.kind == "mcp" {
        let existing: std::collections::HashSet<String> = db
            .ws_mcp_list()?
            .into_iter()
            .map(|e| e.name)
            .collect();
        let path = workspace.join(".agents").join("mcp.json");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => {
                errors.push(format!("读取 {} 失败：{err}", path.display()));
                String::new()
            }
        };
        if !text.trim().is_empty() {
            match serde_json::from_str::<Value>(&text) {
                Ok(root) => {
                    let servers = root
                        .get("mcpServers")
                        .and_then(Value::as_object)
                        .or_else(|| root.as_object());
                    match servers {
                        Some(servers) => {
                            for (name, config) in servers {
                                if !config.is_object() {
                                    errors.push(format!("MCP `{name}` 配置不是对象，已跳过"));
                                    continue;
                                }
                                if existing.contains(name) {
                                    skipped += 1;
                                    continue;
                                }
                                match db.ws_mcp_upsert(
                                    None,
                                    name,
                                    &mcp_config_for_db(config),
                                    true,
                                    "import",
                                    "从 .agents/mcp.json 导入",
                                    &user.0.username,
                                ) {
                                    Ok(_) => {
                                        added += 1;
                                        converted_mcp.push(name.clone());
                                    }
                                    Err(err) => errors.push(format!("导入 MCP `{name}` 失败：{err}")),
                                }
                            }
                        }
                        None => errors.push(format!("{} 不是 JSON 对象，已跳过", path.display())),
                    }
                }
                Err(err) => errors.push(format!("解析 {} 失败：{err}", path.display())),
            }
        }
    } else {
        let existing: std::collections::HashSet<String> = db
            .ws_skill_list()?
            .into_iter()
            .map(|e| e.name)
            .collect();
        let dir = workspace.join(".agents").join("skills");
        let mut files: Vec<(PathBuf, PathBuf, String)> = Vec::new();
        match std::fs::read_dir(&dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if name.starts_with('.') {
                        continue;
                    }
                    if path.is_dir() {
                        let skill_md = path.join("SKILL.md");
                        if skill_md.is_file() {
                            files.push((skill_md, path.clone(), name));
                        }
                    } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                        files.push((path.clone(), dir.clone(), name.trim_end_matches(".md").to_string()));
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => errors.push(format!("读取 {} 失败：{err}", dir.display())),
        }
        for (file, skill_dir, fallback) in files {
            match crate::skills::parse_skill(&file, &skill_dir, &fallback, "ws-db") {
                Some(skill) => {
                    if existing.contains(&skill.name) {
                        skipped += 1;
                        continue;
                    }
                    let managed_dir = workspace
                        .join(".rcode")
                        .join("capabilities")
                        .join("skills")
                        .join(safe_skill_dir_name(&skill.name));
                    match stage_skill_bundle(&skill, &managed_dir)
                        .and_then(|_| {
                            db.ws_skill_upsert(
                                None,
                                &skill.name,
                                &skill.description,
                                &skill.body,
                                &managed_dir.to_string_lossy(),
                                true,
                                "import",
                                "从 .agents/skills 导入",
                                &user.0.username,
                            )
                            .map_err(anyhow::Error::msg)
                        }) {
                        Ok(_) => {
                            added += 1;
                            converted_skills.push((skill.name.clone(), skill.clone()));
                        }
                        Err(err) => errors.push(format!("导入技能 `{}` 失败：{err}", skill.name)),
                    }
                }
                None => errors.push(format!("技能 {} 解析失败，已跳过", file.display())),
            }
        }
    }

    for name in &converted_mcp {
        if let Err(err) = remove_mcp_definition(&workspace, name) {
            errors.push(format!("从 .agents/mcp.json 移除 `{name}` 失败：{err}"));
        }
    }
    for (name, skill) in &converted_skills {
        if let Err(err) = remove_skill_definition(&workspace, name, Some(skill)) {
            errors.push(format!("从 .agents/skills 移除 `{name}` 失败：{err}"));
        }
    }
    if added > 0 {
        invalidate_workspace_sessions(&state, &workspace).await;
    }
    Ok(Json(json!({ "ok": true, "added": added, "skipped": skipped, "errors": errors })))
}

/// Locate one server definition by name in the `.agents/mcp.json` files.
/// `skills::roots` yields user root first and workspace root last, and each
/// later file overwrites the earlier one — so keeping the last match gives the
/// same precedence as `mcp::load_configs`.
fn find_mcp_config(workspace: &std::path::Path, name: &str) -> Option<Value> {
    let mut found = None;
    for (root, _kind) in crate::skills::roots(workspace) {
        let Ok(text) = std::fs::read_to_string(root.join("mcp.json")) else { continue };
        let Ok(parsed) = serde_json::from_str::<Value>(&text) else { continue };
        let servers = parsed
            .get("mcpServers")
            .and_then(Value::as_object)
            .or_else(|| parsed.as_object());
        if let Some(config) = servers.and_then(|map| map.get(name)).cloned() {
            found = Some(config);
        }
    }
    found
}

/// Convert the single item an admin clicked on into a version-managed row.
/// Idempotent by name: if it is already managed the existing id is returned
/// without creating a new version.
async fn import_one_workspace_capability(
    State(state): State<SharedState>,
    user: CurrentUser,
    Json(body): Json<CapabilityImportOneBody>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(body.kind.as_str(), "mcp" | "skills") {
        return Err(ApiError::bad(anyhow!("kind 必须是 mcp 或 skills")));
    }
    if body.name.trim().is_empty() {
        return Err(ApiError::bad(anyhow!("name 不能为空")));
    }
    let (workspace, db) = state.workspace_db_for(&user.0).await?;
    let id = if body.kind == "mcp" {
        if db.ws_mcp_list()?.iter().any(|e| e.name == body.name) {
            return Ok(Json(json!({ "ok": true, "already_managed": true })));
        }
        let config = find_mcp_config(&workspace, &body.name)
            .or_else(|| {
                // Cards sourced from the global registry have no .agents file;
                // copy their stored config instead.
                state
                    .global
                    .mcp_list()
                    .ok()?
                    .into_iter()
                    .find(|m| m.name == body.name)
                    .map(|m| m.config)
            })
            .ok_or_else(|| {
                ApiError::bad(anyhow!("找不到 MCP `{}` 的文件或全局配置", body.name))
            })?;
        let id = db.ws_mcp_upsert(
            None,
            &body.name,
            &mcp_config_for_db(&config),
            true,
            "card",
            "从卡片转入版本管理",
            &user.0.username,
        )?;
        // The DB is now authoritative; drop the file copy so its `disabled`
        // flag can no longer keep the server off.
        remove_mcp_definition(&workspace, &body.name)?;
        id
    } else {
        if db.ws_skill_list()?.iter().any(|e| e.name == body.name) {
            return Ok(Json(json!({ "ok": true, "already_managed": true })));
        }
        // The card carries the SKILL.md path when available (file-based
        // skills), otherwise fall back to scanning the workspace `.agents`.
        let resolved = match body.path.as_ref().map(PathBuf::from) {
            Some(path) if path.is_file() => {
                let dir = path.parent().map(PathBuf::from).unwrap_or_default();
                crate::skills::parse_skill(&path, &dir, &body.name, "ws-db")
            }
            _ => None,
        };
        let skill = match resolved {
            Some(skill) => skill,
            None => {
                // No usable path on the card (e.g. a DB-backed skill): look
                // the name up in the workspace `.agents/skills` directory.
                let root = workspace.join(".agents").join("skills");
                let mut found = None;
                if let Ok(entries) = std::fs::read_dir(&root) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let (candidate, dir) = if path.is_dir() {
                            (path.join("SKILL.md"), path.clone())
                        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                            (path.clone(), root.clone())
                        } else {
                            continue;
                        };
                        if !candidate.is_file() {
                            continue;
                        }
                        if let Some(skill) =
                            crate::skills::parse_skill(&candidate, &dir, &body.name, "ws-db")
                        {
                            if skill.name == body.name {
                                found = Some(skill);
                                break;
                            }
                        }
                    }
                }
                found.ok_or_else(|| {
                    ApiError::bad(anyhow!("找不到技能 `{}` 的 SKILL.md", body.name))
                })?
            }
        };
        // Copy bundled files into .rcode before deleting the .agents source.
        let managed_dir = workspace
            .join(".rcode")
            .join("capabilities")
            .join("skills")
            .join(safe_skill_dir_name(&skill.name));
        stage_skill_bundle(&skill, &managed_dir)?;
        let id = db.ws_skill_upsert(
            None,
            &skill.name,
            &skill.description,
            &skill.body,
            &managed_dir.to_string_lossy(),
            true,
            "card",
            "从卡片转入版本管理",
            &user.0.username,
        )?;
        remove_skill_definition(&workspace, &body.name, Some(&skill))?;
        id
    };
    invalidate_workspace_sessions(&state, &workspace).await;
    Ok(Json(json!({ "ok": true, "id": id })))
}

/// Version history of one workspace capability. Mirrors the global
/// `/api/capabilities/{kind}/{id}/versions` shape so the browser can reuse the
/// same preview / diff / rollback panel.
async fn workspace_cap_versions(
    State(state): State<SharedState>,
    user: CurrentUser,
    Path((kind, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(kind.as_str(), "mcp" | "skills") {
        return Err(ApiError::bad(anyhow!("kind 必须是 mcp 或 skills")));
    }
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let versions = if kind == "mcp" {
        db.ws_mcp_versions(&id)?
    } else {
        db.ws_skill_versions(&id)?
    };
    Ok(Json(json!({ "versions": versions })))
}

/// One historical snapshot. MCP configs get the same secret redaction as the
/// live view; skills return the authoritative SKILL.md body.
async fn workspace_cap_version(
    State(state): State<SharedState>,
    user: CurrentUser,
    Path((kind, id, version)): Path<(String, String, i64)>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(kind.as_str(), "mcp" | "skills") {
        return Err(ApiError::bad(anyhow!("kind 必须是 mcp 或 skills")));
    }
    let (_, db) = state.workspace_db_for(&user.0).await?;
    if kind == "mcp" {
        let config = db
            .ws_mcp_version_config(&id, version)?
            .ok_or_else(|| ApiError::bad(anyhow!("版本 {version} 不存在")))?;
        Ok(Json(json!({ "version": version, "config": redact_mcp_config(&config) })))
    } else {
        let body = db
            .ws_skill_version_body(&id, version)?
            .ok_or_else(|| ApiError::bad(anyhow!("版本 {version} 不存在")))?;
        Ok(Json(json!({ "version": version, "body": body })))
    }
}

async fn workspace_cap_rollback(
    State(state): State<SharedState>,
    user: CurrentUser,
    Path((kind, id)): Path<(String, String)>,
    Json(body): Json<RollbackBody>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(kind.as_str(), "mcp" | "skills") {
        return Err(ApiError::bad(anyhow!("kind 必须是 mcp 或 skills")));
    }
    let (workspace, db) = state.workspace_db_for(&user.0).await?;
    if kind == "mcp" {
        db.ws_mcp_rollback(&id, body.version, &user.0.username)?;
    } else {
        db.ws_skill_rollback(&id, body.version, &user.0.username)?;
    }
    // Rollback changes the effective tool set; drop this workspace's caches.
    invalidate_workspace_sessions(&state, &workspace).await;
    Ok(Json(json!({ "ok": true })))
}

async fn activate_workspace(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ws = state
        .global
        .workspace_by_id(&id)?
        .ok_or_else(|| ApiError::bad(anyhow!("工作区 {id} 不存在")))?;
    state.global.set_config("active_workspace_id", &id)?;
    refresh_config(&state).await?;
    Ok(Json(json!({ "ok": true, "workspace": ws })))
}

// ---------------------------------------------------------------------------
// sessions
// ---------------------------------------------------------------------------

async fn find_session(
    state: &SharedState,
    id: &str,
    user: &Principal,
) -> Result<Arc<Session>, ApiError> {
    if !state.owns_session(user, id).await? {
        return Err(ApiError::forbidden("无权访问其他用户的会话"));
    }
    // Bind before the branch: a temporary guard would live until the end of
    // the block, and this lock must never be held across an await.
    let existing = state.sessions.read().await.get(id).cloned();
    if let Some(session) = existing {
        return Ok(session);
    }
    // A session created while the server runs (a sub-agent child session) is
    // not in the in-memory map yet: load it from its workspace DB on demand.
    if let Some(session) = load_persisted_session(state, id).await {
        state
            .sessions
            .write()
            .await
            .insert(id.to_string(), session.clone());
        return Ok(session);
    }
    Err(ApiError::bad(anyhow!("会话 {id} 不存在")))
}

/// Rebuild the runtime handle of a persisted session that is missing from the
/// in-memory map. Sub-agent child sessions are created mid-run, so they only
/// reach the map when someone opens them.
async fn load_persisted_session(state: &SharedState, id: &str) -> Option<Arc<Session>> {
    let workspaces = state.workspaces.read().await;
    for db in workspaces.values() {
        let Ok(metas) = db.list_sessions() else {
            continue;
        };
        let Some(meta) = metas.into_iter().find(|m| m.id == id) else {
            continue;
        };
        return Some(Session::new(
            db.clone(),
            state.global.clone(),
            meta,
            state.config.clone(),
            state.auto_approve.clone(),
            state.limiter.clone(),
        ));
    }
    None
}

/// Warm the session full-text index in the background at startup, so the first
/// search answers from a caught-up derivation instead of a partial one. Bounded
/// and best-effort: every search still catches the index up on its own, and the
/// rows are a derivation of `events` (never a second source of truth).
pub async fn warm_search_index(state: SharedState) {
    let dbs: Vec<Arc<WorkspaceDb>> = state.workspaces.read().await.values().cloned().collect();
    tokio::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || {
            for db in dbs {
                match db.search_index_pending(20_000) {
                    Ok(coverage) if !coverage.complete => tracing::info!(
                        "search index: {} docs so far, backlog remains in {}",
                        coverage.docs,
                        db.data_root().display()
                    ),
                    Ok(_) => {}
                    Err(err) => tracing::warn!("search index: {err:#}"),
                }
            }
        })
        .await;
    });
}

/// Sessions are grouped by workspace. With auth on, each user sees only the
/// sessions they own (admin included); regular users additionally see only
/// their single locked workspace group. With auth off behaviour is unchanged.
async fn list_sessions(
    State(state): State<SharedState>,
    user: CurrentUser,
) -> Result<Json<Value>, ApiError> {
    let enforced = state.auth.read().await.enabled;
    let workspaces = state.global.workspaces()?;
    let (_, active_id) = state.global.active_ids()?;
    // A regular user is pinned to one workspace; compute its id once.
    let locked_id = if enforced && !user.0.is_admin() {
        let root = state.workspace_for(&user.0).await?;
        state.global.ensure_workspace(&root, "workspace")?.id
    } else {
        String::new()
    };
    // Each Session carries its live running flag in memory only (nothing is
    // written to the session row), so enrich the persisted metas here.
    let running_ids: std::collections::HashSet<String> = state
        .sessions
        .read()
        .await
        .iter()
        .filter(|(_, s)| s.is_running())
        .map(|(id, _)| id.clone())
        .collect();
    let dbs = state.workspaces.read().await;
    let mut groups = Vec::new();
    for w in &workspaces {
        if !locked_id.is_empty() && w.id != locked_id {
            continue;
        }
        let sessions = match dbs.get(&w.id) {
            Some(db) => db.list_sessions()?,
            None => Vec::new(),
        };
        // Ownership filter: unowned (pre-auth) sessions are hidden once auth is
        // on, including from admin — "everyone sees only their own".
        let sessions: Vec<_> = if enforced {
            sessions
                .into_iter()
                .filter(|m| {
                    state
                        .global
                        .session_owner(&m.id)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some(user.0.username.as_str())
                })
                .collect()
        } else {
            sessions
        };
        groups.push(json!({
            "id": w.id,
            "name": w.name,
            "path": w.path,
            "active": w.id == active_id || w.id == locked_id,
            "sessions": sessions
                .into_iter()
                .map(|m| json!({
                    "id": m.id,
                    "title": m.title,
                    "created_at": m.created_at,
                    "provider": m.provider,
                    "model": m.model,
                    "workspace_id": m.workspace_id,
                    "workspace": m.workspace,
                    "running": running_ids.contains(&m.id),
                }))
                .collect::<Vec<_>>(),
        }));
    }
    let effective_active = if locked_id.is_empty() { active_id } else { locked_id };
    Ok(Json(json!({
        "groups": groups,
        "active_workspace_id": effective_active,
    })))
}

async fn create_session(
    State(state): State<SharedState>,
    user: CurrentUser,
    Json(req): Json<CreateSessionRequest>,
) -> Result<Json<Value>, ApiError> {
    // Regular users always create in their locked workspace; admin uses the
    // global active workspace.
    let root = state.workspace_for(&user.0).await?;
    let ws = state
        .global
        .ensure_workspace(&root, "workspace")?;
    let ws_id = ws.id.clone();
    let db = state
        .workspace_db(&ws_id)
        .await
        .ok_or_else(|| ApiError::bad(anyhow!("工作区数据库未就绪：{}", ws.path)))?;
    let cfg = state.effective_config_for(&user.0).await?;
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
    if state.auth.read().await.enabled {
        state.global.claim_session(&meta.id, &user.0.username)?;
    }
    let session = Session::new(
        db,
        state.global.clone(),
        meta.clone(),
        state.config.clone(),
        state.auto_approve.clone(),
        state.limiter.clone(),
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

/// Fork a session into an independent copy that keeps the selected history.
///
/// `at_seq` is the seq of an `agent_end` event — the END of a completed turn,
/// never the question that started it. The child inherits every message the
/// model saw up to and including that answer, so the next input in the child is
/// a genuinely new question instead of a repeat. Omitting it selects the latest
/// completed turn. `agent_end.message_count` is the single anchor that keeps
/// the copied `events` prefix and `messages` prefix describing the same
/// conversation — cutting one without the other would either replay a reply
/// the model cannot see or feed it an orphan user turn.
async fn fork_session(
    State(state): State<SharedState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Json(req): Json<ForkSessionRequest>,
) -> Result<Json<Value>, ApiError> {
    let src = find_session(&state, &id, &user.0).await?;
    let events = src.store.read_events(&id, 0)?;
    let last_compaction = events
        .iter()
        .rev()
        .find(|e| e.kind == "compaction")
        .map(|e| e.seq)
        .unwrap_or(0);

    // Resolve the anchor to an `agent_end` (end of a completed turn). Both the
    // default and the explicit path land on the same event kind, so an
    // in-progress run — which has not emitted its `agent_end` yet — can never
    // leak a half-written transcript into the child.
    let end = match req.at_seq {
        // No explicit anchor: the latest completed turn.
        None => events.iter().rev().find(|e| e.kind == "agent_end"),
        Some(at) => {
            let event = events
                .iter()
                .find(|e| e.seq == at)
                .ok_or_else(|| ApiError::bad(anyhow!("事件 {at} 不属于会话 {id}")))?;
            if event.kind != "agent_end" {
                return Err(ApiError::bad(anyhow!(
                    "只能在一轮会话的结尾派生，请点击回答下方的「从此分支」"
                )));
            }
            Some(event)
        }
    };
    let (event_seq, message_count) = match end {
        None => (None, None),
        Some(end) => {
            let count = end
                .payload
                .get("message_count")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| ApiError::bad(anyhow!("该轮次缺少上下文边界，无法派生")))?;
            if end.seq < last_compaction {
                return Err(ApiError::bad(anyhow!(
                    "该轮次的历史已被上下文压缩合并，请从压缩之后的轮次派生"
                )));
            }
            (Some(end.seq), Some(count as usize))
        }
    };

    let title = req
        .title
        .map(|t| t.trim().chars().take(80).collect::<String>())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| format!("{} · 分支", src.meta.title).chars().take(80).collect());
    let meta = SessionMeta {
        id: format!("s-{}", Uuid::new_v4().simple()),
        title,
        created_at: now_ms(),
        provider: src.meta.provider.clone(),
        model: src.meta.model.clone(),
        workspace_id: src.meta.workspace_id.clone(),
        workspace: src.meta.workspace.clone(),
    };

    // Fork inside the source session's workspace: its transcript and file
    // references only make sense there, and a regular user's sessions are
    // already pinned to their own workspace.
    let db = src.store.clone();
    db.fork_session(&id, &meta, event_seq, message_count)?;
    if state.auth.read().await.enabled {
        state.global.claim_session(&meta.id, &user.0.username)?;
    }

    let session = Session::new(
        db,
        state.global.clone(),
        meta.clone(),
        state.config.clone(),
        state.auto_approve.clone(),
        state.limiter.clone(),
    );
    session.bus.emit(
        "forked",
        json!({
            "from": id,
            "title": src.meta.title,
            "at_seq": req.at_seq,
            "messages": message_count,
        }),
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
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
    Json(req): Json<RenameSessionRequest>,
) -> Result<Json<Value>, ApiError> {
    let title: String = req.title.trim().chars().take(80).collect();
    if title.is_empty() {
        return Err(ApiError::bad(anyhow!("会话名称不能为空")));
    }
    let session = find_session(&state, &id, &user.0).await?;
    session.rename(title.clone());
    let mut meta = session.meta.clone();
    meta.title = title;
    Ok(Json(json!(meta)))
}

async fn delete_session(
    State(state): State<SharedState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !state.owns_session(&user.0, &id).await? {
        return Err(ApiError::forbidden("无权删除其他用户的会话"));
    }
    state.global.unclaim_session(&id)?;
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
        return Err(ApiError::bad(anyhow!("图片内容为空")));
    }
    if !image.mime_type.starts_with("image/") {
        return Err(ApiError::bad(anyhow!(
            "仅支持图片附件（收到 {}）",
            image.mime_type
        )));
    }
    // base64 expands to 4 chars per 3 bytes; approximate the raw size so a
    // single attachment cannot carry an unbounded payload.
    let raw_len = image.data.len() * 3 / 4;
    if raw_len > MAX_PROMPT_IMAGE_BYTES {
        return Err(ApiError::bad(anyhow!(
            "单张图片过大（约 {} MiB），请压缩后重试（上限 {} MiB）",
            raw_len / (1024 * 1024),
            MAX_PROMPT_IMAGE_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

async fn post_prompt(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
    Json(req): Json<PromptRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id, &user.0).await?;
    session.resolve_managed_capabilities(&state, &user.0).await;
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
        return Err(ApiError::bad(anyhow!("消息不能为空")));
    }
    if session.is_running() {
        return Err(ApiError::bad(anyhow!("该会话正在运行中，请先等待或点击中断")));
    }
    if session.current_title() == "新会话" {
        session.rename(short_title(&text));
    }
    // Resolve the profile for THIS identity on every prompt: admin switches
    // are global, CAS users stay on the defaults configured for them.
    let cfg = state.effective_config_for(&user.0).await?;
    let runner = session.clone();
    let handle = tokio::spawn(async move {
        if let Err(err) = runner.run_prompt(text, images, cfg).await {
            runner
                .bus
                .emit("error", json!({ "message": format!("{err:#}") }));
            runner
                .bus
                .emit("status", json!({ "state": "idle", "text": "空闲" }));
        }
    });
    // Hand the task's own handle to the session so `cancel()` can force-abort it
    // when cooperative cancellation is not enough (a run stuck in a long tool or
    // MCP call would otherwise leave `running` true and replay after refresh).
    session.set_run_handle(handle).await;
    Ok(Json(json!({ "ok": true })))
}

async fn post_cancel(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id, &user.0).await?;
    session.cancel().await;
    Ok(Json(json!({ "ok": true })))
}

/// Hand the current task to an external ACP agent.
///
/// The takeover runs as a background task: it has its own child process, its
/// own permission round-trips and its own lifetime. The session's `running`
/// flag is held by `Session::acp_takeover`, so a second prompt (or a second
/// takeover) is rejected while the external agent works.
async fn post_acp_takeover(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
    Json(req): Json<AcpTakeoverRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id, &user.0).await?;
    // Same as `post_prompt`: resolve workspace-DB / granted managed capabilities
    // before the background task reads them for MCP + skills delivery.
    session.resolve_managed_capabilities(&state, &user.0).await;
    // The takeover needs the effective config of THIS identity (the ACP
    // command is an admin-level setting; a regular user must not be able to
    // point it at an arbitrary binary).
    let cfg = state.effective_config_for(&user.0).await?;
    let agent = cfg.acp_config.active().cloned().unwrap_or_default();
    if !cfg.acp_enabled {
        return Err(ApiError::bad(anyhow!(
            "ACP 接管未启用：请在设置中打开「ACP 接管」开关"
        )));
    }
    if agent.command.trim().is_empty() {
        return Err(ApiError::bad(anyhow!(
            "ACP 接管未配置：请为当前 ACP agent 填写启动命令"
        )));
    }
    if session.is_running() {
        return Err(ApiError::bad(anyhow!("该会话正在运行中，请先等待或点击中断")));
    }
    let mut images = req.images;
    if images.len() > MAX_PROMPT_IMAGES {
        images.truncate(MAX_PROMPT_IMAGES);
    }
    for image in &images {
        validate_prompt_image(image)?;
    }
    let task = if !req.task.trim().is_empty() {
        req.task.trim().to_string()
    } else if !images.is_empty() {
        // Image-only takeover: same default caption as a normal prompt.
        "请分析这张（些）图片。".to_string()
    } else {
        session.last_user_request().await.unwrap_or_default()
    };
    if task.trim().is_empty() {
        return Err(ApiError::bad(anyhow!(
            "ACP 接管需要具体任务：请先在输入框描述任务，再点「ACP 接管」"
        )));
    }
    let runner = session.clone();
    let handle = tokio::spawn(async move {
        if let Err(err) = runner.acp_takeover(task, images, agent).await {
            runner
                .bus
                .emit("error", json!({ "message": format!("{err:#}") }));
            runner
                .bus
                .emit("status", json!({ "state": "idle", "text": "空闲" }));
        }
    });
    // Same contract as `post_prompt`: `cancel()` can force-abort the task.
    session.set_run_handle(handle).await;
    Ok(Json(json!({ "ok": true })))
}

async fn post_approve(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
    Json(req): Json<ApproveRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id, &user.0).await?;
    let resolved = session.approvals.resolve(&req.request_id, req.allow);
    Ok(Json(json!({ "ok": resolved })))
}

async fn post_answer(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
    Json(req): Json<AnswerRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id, &user.0).await?;
    // Deliver the answers to the waiting tool. The tool itself emits
    // `question_resolved` over SSE (mirroring the approval flow).
    let resolved = session.questions.resolve(&req.request_id, req.answers);
    Ok(Json(json!({ "ok": resolved })))
}

async fn get_diffs(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id, &user.0).await?;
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
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let session = find_session(&state, &id, &user.0).await?;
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
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id, &user.0).await?;
    let cfg = state.config.read().await.clone();
    let stats = context_stats::compute(&session.store, &session.bus, &cfg)?;
    Ok(Json(stats))
}

// ---------------------------------------------------------------------------
// session full-text search (derived index over `events`, see storage/search.rs)
// ---------------------------------------------------------------------------

/// Query params for both search endpoints. `fields` is a comma-separated subset
/// of `title,prompt,response,thinking,tool_call,tool_result`; `limit` is clamped
/// server-side; `workspace` / `exclude` only mean something cross-session.
#[derive(Debug, Deserialize)]
struct SessionSearchQuery {
    q: Option<String>,
    fields: Option<String>,
    limit: Option<usize>,
    workspace: Option<String>,
    exclude: Option<String>,
}

fn search_limit(limit: Option<usize>) -> usize {
    limit
        .unwrap_or(crate::storage::search::DEFAULT_LIMIT)
        .clamp(1, crate::storage::search::MAX_LIMIT)
}

fn search_fields(raw: Option<&str>) -> Option<Vec<i64>> {
    let names: Vec<String> = raw?
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    crate::storage::search::field_ids(&names)
}

/// Cross-session search over every workspace the caller may see: admin gets all
/// configured workspaces (optionally narrowed by `workspace`), a regular user
/// only their locked one. Ownership is applied here — the index itself stays
/// ownership-agnostic (invariant 35).
async fn search_sessions(
    State(state): State<SharedState>,
    user: CurrentUser,
    Query(query): Query<SessionSearchQuery>,
) -> Result<Json<Value>, ApiError> {
    let q = query.q.unwrap_or_default().trim().to_string();
    if q.is_empty() {
        return Ok(Json(
            json!({ "query": "", "items": [], "docs": 0, "complete": true }),
        ));
    }
    // Resolve the locked workspace before touching the shared DB map, so no
    // await happens while the read guard is held (same order as `list_sessions`).
    let enforced = state.auth.read().await.enabled;
    let locked_id = if enforced && !user.0.is_admin() {
        let root = state.workspace_for(&user.0).await?;
        state.global.ensure_workspace(&root, "workspace")?.id
    } else {
        String::new()
    };
    let limit = search_limit(query.limit);
    let fields = search_fields(query.fields.as_deref());
    let exclude: Vec<String> = query
        .exclude
        .iter()
        .flat_map(|id| id.split(','))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();
    let dbs = state.workspaces.read().await;
    // Narrow the target list here (async, cheap), then do every SQLite step off
    // the runtime: catching the derived index up writes up to
    // `INDEX_BATCH_ROWS` rows, which must not sit on a tokio worker.
    let mut targets: Vec<(String, Arc<WorkspaceDb>)> = Vec::new();
    for (id, db) in dbs.iter() {
        if !locked_id.is_empty() {
            if *id != locked_id {
                continue;
            }
        } else if let Some(want) = query.workspace.as_deref() {
            if want != *id {
                continue;
            }
        }
        targets.push((id.clone(), db.clone()));
    }
    drop(dbs);
    let global = state.global.clone();
    let username = user.0.username.clone();
    let payload = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let mut items: Vec<crate::storage::search::Hit> = Vec::new();
        let mut docs = 0usize;
        let mut complete = true;
        for (_id, db) in &targets {
            // Visible sessions of this workspace: with auth on, only the caller's
            // own (unowned pre-auth sessions stay hidden from everyone, as in the
            // session list).
            let only: Option<Vec<String>> = if enforced {
                let mut allowed = Vec::new();
                for meta in db.list_sessions()? {
                    if global.session_owner(&meta.id)? == Some(username.clone()) {
                        allowed.push(meta.id);
                    }
                }
                Some(allowed)
            } else {
                None
            };
            let filter = crate::storage::search::Filter {
                only: only.as_deref(),
                exclude: &exclude,
                fields: fields.as_deref(),
                limit,
            };
            let answer = db.search_sessions(&q, &filter)?;
            docs += answer.docs;
            complete &= answer.complete;
            items.extend(answer.items);
        }
        // Re-rank across workspaces: score first, then recency.
        items.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.time.cmp(&a.time))
        });
        items.truncate(limit);
        Ok(json!({
            "query": q,
            "items": items,
            "docs": docs,
            "complete": complete,
        }))
    })
    .await
    .map_err(|err| ApiError::bad(anyhow!("会话搜索任务失败：{err}")))??;
    Ok(Json(payload))
}

/// Every match inside one session, ranked, so the browser can jump between them.
async fn search_one_session(
    State(state): State<SharedState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Query(query): Query<SessionSearchQuery>,
) -> Result<Json<Value>, ApiError> {
    let q = query.q.unwrap_or_default().trim().to_string();
    if q.is_empty() {
        return Ok(Json(
            json!({ "query": "", "items": [], "docs": 0, "complete": true }),
        ));
    }
    // `find_session` enforces ownership (invariant 35) and binds the store that
    // holds this session's derived index rows.
    let session = find_session(&state, &id, &user.0).await?;
    let store = session.store.clone();
    let fields = search_fields(query.fields.as_deref());
    let limit = search_limit(query.limit);
    // Same rule as the cross-session endpoint: index catch-up is blocking work.
    let payload = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let answer = store.search_session(&id, &q, fields.as_deref(), limit)?;
        Ok(json!({
            "query": answer.query,
            "items": answer.items,
            "docs": answer.docs,
            "complete": answer.complete,
        }))
    })
    .await
    .map_err(|err| ApiError::bad(anyhow!("会话搜索任务失败：{err}")))??;
    Ok(Json(payload))
}

// ---------------------------------------------------------------------------
// memory: list / delete stored memories (workspace + global scopes)
// ---------------------------------------------------------------------------

/// Query params for the memory endpoints. `session` locates the workspace store
/// (falling back to the active workspace); `scope` selects which store a delete
/// targets ("workspace" or "global").
#[derive(Debug, Deserialize)]
struct MemoryQuery {
    session: Option<String>,
    scope: Option<String>,
}

/// List unexpired memories for a session's workspace + the global store.
/// Without a `session` param it falls back to the globally active workspace.
async fn get_memory(
    State(state): State<SharedState>, user: CurrentUser,
    Query(query): Query<MemoryQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = memory_workspace_store(&state, &user.0, query.session.as_deref()).await?;
    let ws_mem = workspace.list_workspace_memory()?;
    let global_mem = state.global.list_global_memory()?;
    Ok(Json(json!({ "workspace": ws_mem, "global": global_mem })))
}

/// Copy a workspace memory into the global store so it applies to every
/// workspace. A fresh id is generated; an identical global row is not duplicated.
async fn promote_memory(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim();
    if id.is_empty() {
        return Err(ApiError::bad(anyhow!("缺少记忆 id")));
    }
    let session = body.get("session").and_then(Value::as_str);
    let workspace = memory_workspace_store(&state, &user.0, session).await?;
    let rec = workspace.list_workspace_memory()?.into_iter()
        .find(|m| m.id == id)
        .ok_or_else(|| ApiError::bad(anyhow!("工作区记忆不存在")))?;
    let global = state.global.list_global_memory()?;
    if let Some(existing) = global.iter().find(|m| m.title == rec.title && m.content == rec.content) {
        return Ok(Json(json!({ "created": false, "memory": existing })));
    }
    let mut copy = rec;
    copy.id.clear();
    copy.scope = crate::storage::protocol::MEMORY_SCOPE_GLOBAL.to_string();
    copy.created_at = 0;
    let saved = state.global.save_global_memory(&copy)?;
    Ok(Json(json!({ "created": true, "memory": saved })))
}

/// Delete one memory by id from the targeted scope.
async fn delete_memory(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
    Query(query): Query<MemoryQuery>,
) -> Result<Json<Value>, ApiError> {
    let scope = query.scope.as_deref().unwrap_or("workspace");
    let deleted = if scope == "global" {
        state.global.delete_global_memory(&id)?
    } else {
        let workspace = memory_workspace_store(&state, &user.0, query.session.as_deref()).await?;
        workspace.delete_workspace_memory(&id)?
    };
    Ok(Json(json!({ "deleted": deleted })))
}

/// Resolve the WorkspaceDb to read/write workspace-scope memories. Prefers the
/// given session's store; falls back to the globally active workspace.
async fn memory_workspace_store(
    state: &SharedState,
    user: &Principal,
    session_id: Option<&str>,
) -> Result<Arc<WorkspaceDb>, ApiError> {
    if let Some(id) = session_id {
        if !id.trim().is_empty() {
            return Ok(find_session(state, id, user).await?.store.clone());
        }
    }
    let (_, ws_id) = state.global.active_ids()?;
    state
        .workspace_db(&ws_id)
        .await
        .ok_or_else(|| ApiError::bad(anyhow!("当前工作区数据库不可用")))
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
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
    Query(query): Query<SinceQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let session = find_session(&state, &id, &user.0).await?;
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
    State(state): State<SharedState>, user: CurrentUser,
    Query(query): Query<PathQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::workspace::tree(
        &workspace,
        query.path.as_deref(),
    )?))
}

async fn get_file(
    State(state): State<SharedState>, user: CurrentUser,
    Query(query): Query<PathQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    let path = query.path.ok_or_else(|| ApiError::bad(anyhow!("缺少 path 参数")))?;
    Ok(Json(crate::workspace::read_file(&workspace, &path)?))
}

/// Search the workspace files by name or content. Query params:
/// - `q`: the search term (matched against file names and, for text files,
///   against the file content).
/// - `mode`: `name` (default) matches file names only; `content` matches
///   file names and text-file content.
/// Results are workspace-relative paths sorted by path.
async fn workspace_search(
    State(state): State<SharedState>, user: CurrentUser,
    Query(query): Query<SearchQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    let q = query.q.ok_or_else(|| ApiError::bad(anyhow!("缺少 q 参数")))?;
    if q.trim().is_empty() {
        return Ok(Json(json!({ "items": [], "root": workspace.to_string_lossy() })));
    }
    let mode = query.mode.unwrap_or_else(|| "name".to_string());
    if mode != "name" && mode != "content" {
        return Err(ApiError::bad(anyhow!("mode 只能是 name 或 content")));
    }
    Ok(Json(crate::workspace::search(&workspace, &q, &mode)?))
}

/// Stream a workspace file to the browser as a download attachment. The file
/// name is RFC 5987 encoded so non-ASCII names survive the header.
async fn download_file(
    State(state): State<SharedState>, user: CurrentUser,
    Query(query): Query<PathQuery>,
) -> Result<Response, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    let rel = query.path.ok_or_else(|| ApiError::bad(anyhow!("缺少 path 参数")))?;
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
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<UploadInitBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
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
        .ok_or_else(|| ApiError::bad(anyhow!("缺少 upload_id")))?;
    let index = params
        .chunk_index
        .ok_or_else(|| ApiError::bad(anyhow!("缺少 chunk_index")))?;
    let mut uploads = state.uploads.lock().await;
    crate::workspace::upload_chunk(&mut uploads, &upload_id, index, &body)?;
    Ok(Json(json!({ "ok": true })))
}

async fn upload_complete(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<UploadIdBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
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
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<PathBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::workspace::create_dir(&workspace, &body.path)?))
}

/// Delete a file or directory (recursive) inside the workspace. This is the
/// browser's explicit destructive action, confirmed client-side first.
async fn delete_path(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<PathBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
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

#[derive(Debug, Deserialize)]
pub struct GitShowQuery {
    pub sha: String,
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
pub struct GitPushBody {
    /// Multi-remote push: the checked remotes from the panel. Empty / absent
    /// keeps the old single-remote behavior (upstream or default remote).
    #[serde(default)]
    pub remotes: Vec<String>,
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
    #[serde(default)]
    pub base: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GitTargetBody {
    pub target: String,
}

#[derive(Debug, Deserialize)]
pub struct GitIdentityBody {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Deserialize)]
pub struct GitRemoteBody {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Deserialize)]
pub struct GitRemoteNameBody {
    pub name: String,
}

async fn git_remotes(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::remotes(&workspace).await?))
}

async fn git_add_remote(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<GitRemoteBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::add_remote(&workspace, &body.name, &body.url).await?))
}

async fn git_remove_remote(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<GitRemoteNameBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::remove_remote(&workspace, &body.name).await?))
}

/// `git init` for a workspace that is not yet a repository.
async fn git_init(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::init(&workspace).await?))
}

async fn git_get_identity(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::get_identity(&workspace).await))
}

async fn git_set_identity(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<GitIdentityBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::set_identity(&workspace, &body.name, &body.email).await?))
}

async fn git_status(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::status(&workspace).await?))
}

async fn git_diff(
    State(state): State<SharedState>, user: CurrentUser,
    Query(query): Query<GitDiffQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    // Workspace-relative path; safe_join rejects absolute paths and `..`.
    crate::workspace::safe_join(&workspace, &query.path)?;
    if let Some(orig) = query.orig_path.as_deref() {
        crate::workspace::safe_join(&workspace, orig)?;
    }
    Ok(Json(crate::git::diff(&workspace, &query.path, query.orig_path.as_deref()).await?))
}

async fn git_log(
    State(state): State<SharedState>, user: CurrentUser,
    Query(query): Query<GitLogQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::log(&workspace, query.count.unwrap_or(20)).await?))
}

/// File-level detail for one commit (expandable log rows in the git panel).
async fn git_show(
    State(state): State<SharedState>, user: CurrentUser,
    Query(query): Query<GitShowQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::show(&workspace, &query.sha).await?))
}

// --- git mutations (Web UI confirms before calling) ---

async fn git_stage(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::stage(&workspace).await?))
}

async fn git_commit(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<GitCommitBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::commit(&workspace, &body.message, body.amend).await?))
}

async fn git_head_message(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::head_message(&workspace).await?))
}

/// AI-drafted commit message. Uses the active model profile directly (no
/// Session/Agent), so nothing is written to the session log or message history.
async fn git_generate_message(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<GitGenerateBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    let cfg = state.config.read().await.clone();
    Ok(Json(crate::git::generate_message(
        &workspace,
        &cfg,
        &body.mode,
        body.language.as_deref(),
        Some(state.limiter.as_ref()),
    ).await?))
}

async fn git_amend_check(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::amend_check(&workspace).await?))
}

async fn git_push(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<GitPushBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::push(&workspace, &body.remotes).await?))
}

async fn git_stash(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<GitStashBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::stash(
        &workspace,
        body.message.as_deref(),
        body.include_untracked,
    ).await?))
}

async fn git_stash_pop(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<GitRefBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::stash_pop(&workspace, &body.ref_).await?))
}

async fn git_fetch(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::fetch(&workspace).await?))
}

async fn git_pull(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::pull(&workspace).await?))
}

async fn git_branches(State(state): State<SharedState>, user: CurrentUser) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::branches(&workspace).await?))
}

async fn git_checkout(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<GitTargetBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::checkout(&workspace, &body.target).await?))
}

async fn git_create_branch(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<GitBranchBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    Ok(Json(crate::git::create_branch(&workspace, &body.branch, body.base.as_deref()).await?))
}

async fn git_discard(
    State(state): State<SharedState>, user: CurrentUser,
    Json(body): Json<PathBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_for(&user.0).await?;
    // Reject absolute paths and `..`.
    crate::workspace::safe_join(&workspace, &body.path)?;
    Ok(Json(crate::git::discard(&workspace, &body.path).await?))
}
// ---------------------------------------------------------------------------
// benchmark evaluation
// ---------------------------------------------------------------------------

const XLSX_MIME: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

#[derive(serde::Deserialize)]
struct BenchUploadRequest {
    name: Option<String>,
    filename: String,
    /// Base64-encoded .xlsx bytes (frontend reads the file via FileReader).
    data_b64: String,
}

async fn bench_datasets(
    State(state): State<SharedState>, user: CurrentUser,
) -> Result<Json<Value>, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    Ok(Json(json!({ "datasets": db.bench_dataset_list()? })))
}

async fn bench_dataset_upload(
    State(state): State<SharedState>, user: CurrentUser,
    Json(req): Json<BenchUploadRequest>,
) -> Result<Json<Value>, ApiError> {
    use base64::Engine;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(req.data_b64.as_bytes())
        .map_err(|e| ApiError::bad(anyhow!("base64 解码失败：{e}")))?;
    // A dataset is a structured table, not a payload dump: 16 MiB is far
    // beyond any reasonable case sheet.
    if raw.len() > 16 * 1024 * 1024 {
        return Err(ApiError::bad(anyhow!("文件过大（上限 16 MiB）")));
    }
    let cases = crate::bench::dataset::parse_xlsx(&raw)?;
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let name = req
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| req.filename.trim_end_matches(".xlsx").to_string());
    let id = crate::bench::dataset::import(&db, &name, &req.filename, cases)?;
    Ok(Json(json!({ "id": id })))
}

async fn bench_dataset_detail(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let dataset = db
        .bench_dataset_list()?
        .into_iter()
        .find(|d| d.id == id)
        .ok_or_else(|| ApiError::bad(anyhow!("数据集不存在：{id}")))?;
    let cases = db.bench_dataset_cases(&id)?;
    Ok(Json(json!({ "dataset": dataset, "cases": cases })))
}

async fn bench_dataset_template() -> Result<Response, ApiError> {
    let bytes = crate::bench::export::dataset_template()?;
    Ok(xlsx_response(bytes, "评测集模板.xlsx"))
}

async fn bench_dataset_export(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let dataset = db
        .bench_dataset_list()?
        .into_iter()
        .find(|d| d.id == id)
        .ok_or_else(|| ApiError::bad(anyhow!("数据集不存在：{id}")))?;
    let cases = db.bench_dataset_cases(&id)?;
    let bytes = crate::bench::export::dataset_report(&cases)?;
    Ok(xlsx_response(bytes, &format!("评测集-{}.xlsx", dataset.name)))
}

fn xlsx_response(bytes: Vec<u8>, filename: &str) -> Response {
    let stem = filename.trim_end_matches(".xlsx");
    let (ascii, encoded) = crate::export::content_disposition(stem);
    let disposition = format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}.xlsx");
    (
        [
            (CONTENT_TYPE, XLSX_MIME),
            (CONTENT_DISPOSITION, disposition.as_str()),
        ],
        bytes,
    )
        .into_response()
}

async fn bench_dataset_delete(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    Ok(Json(json!({ "ok": db.bench_dataset_delete(&id)? })))
}

async fn bench_runs(
    State(state): State<SharedState>, user: CurrentUser,
) -> Result<Json<Value>, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    Ok(Json(json!({ "runs": db.bench_run_list()? })))
}

#[derive(serde::Deserialize)]
struct BenchRunStartRequest {
    dataset_id: String,
    name: Option<String>,
    /// Registry ids to evaluate; empty = the caller's currently active model.
    #[serde(default)]
    model_ids: Vec<String>,
    /// Skill / MCP version pins to evaluate, one run each; empty = as-is.
    #[serde(default)]
    variants: Vec<crate::bench::snapshot::Variant>,
}

async fn bench_run_start(
    State(state): State<SharedState>, user: CurrentUser,
    Json(req): Json<BenchRunStartRequest>,
) -> Result<Json<Value>, ApiError> {
    let picks = req
        .model_ids
        .into_iter()
        .map(|id| crate::bench::runner::ModelPick { registry_id: id })
        .collect();
    let ids = crate::bench::runner::start_batch(state, user.0, &req.dataset_id, picks, req.variants, req.name).await?;
    Ok(Json(json!({ "ids": ids })))
}

/// Skills and MCP servers with their version history, for building variants
/// in the run dialog. Secrets (env / headers) are never included.
async fn bench_capabilities(
    State(state): State<SharedState>, user: CurrentUser,
) -> Result<Json<Value>, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let mut skills = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for s in db.ws_skill_list()? {
        seen.insert(s.name.clone());
        let versions = db.ws_skill_versions(&s.id).unwrap_or_default();
        skills.push(json!({
            "id": s.id, "name": s.name, "kind": "skill", "origin": "workspace-db",
            "enabled": s.enabled, "active_version": s.active_version,
            "versions": version_views(&versions, s.active_version),
        }));
    }
    for s in state.global.skills_list()? {
        if !seen.insert(s.name.clone()) {
            continue;
        }
        let versions = state.global.skill_versions(&s.id).unwrap_or_default();
        skills.push(json!({
            "id": s.id, "name": s.name, "kind": "skill", "origin": "global-db",
            "enabled": s.enabled, "active_version": s.active_version,
            "versions": version_views(&versions, s.active_version),
        }));
    }
    let mut mcps = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for m in db.ws_mcp_list()? {
        seen.insert(m.name.clone());
        let versions = db.ws_mcp_versions(&m.id).unwrap_or_default();
        mcps.push(json!({
            "id": m.id, "name": m.name, "kind": "mcp", "origin": "workspace-db",
            "enabled": m.enabled, "active_version": m.active_version,
            "versions": version_views(&versions, m.active_version),
        }));
    }
    for m in state.global.mcp_list()? {
        if !seen.insert(m.name.clone()) {
            continue;
        }
        let versions = state.global.mcp_versions(&m.id).unwrap_or_default();
        mcps.push(json!({
            "id": m.id, "name": m.name, "kind": "mcp", "origin": "global-db",
            "enabled": m.enabled, "active_version": m.active_version,
            "versions": version_views(&versions, m.active_version),
        }));
    }
    Ok(Json(json!({ "skills": skills, "mcp_servers": mcps })))
}

fn version_views(versions: &[crate::protocol::CapabilityVersion], active: i64) -> Vec<Value> {
    let mut rows: Vec<Value> = versions
        .iter()
        .map(|v| {
            json!({
                "version": v.version,
                "note": v.note,
                "created_at": v.created_at,
                "created_by": v.created_by,
                "active": v.version == active,
            })
        })
        .collect();
    rows.sort_by_key(|v| std::cmp::Reverse(v.get("version").and_then(|x| x.as_i64()).unwrap_or(0)));
    rows
}

/// Selectable models for the run dialog (registry entries only — API keys are
/// never returned to the browser).
async fn bench_models(
    State(state): State<SharedState>, user: CurrentUser,
) -> Result<Json<Value>, ApiError> {
    let cfg = state.effective_config_for(&user.0).await?;
    let models: Vec<Value> = state
        .global
        .models()?
        .into_iter()
        .filter(|m| m.enabled)
        .map(|m| {
            json!({
                "id": m.id,
                "name": m.name,
                "provider": m.provider,
                "model_id": m.model_id,
                "active": m.model_id == cfg.model_id && m.provider == cfg.provider,
            })
        })
        .collect();
    Ok(Json(json!({ "models": models, "active": { "model": cfg.model_id, "provider": cfg.provider } })))
}

/// One joined result row for the detail API / report builder.
type ReportRow = crate::bench::export::ReportRow;

fn join_report_rows(
    db: &WorkspaceDb,
    dataset_id: &str,
    results: Vec<crate::store::BenchResultRow>,
) -> Vec<ReportRow> {
    let names: std::collections::HashMap<String, (String, String)> = db
        .bench_dataset_cases(dataset_id)
        .unwrap_or_default()
        .into_iter()
        .map(|c| (c.id, (c.name, c.expected)))
        .collect();
    results
        .into_iter()
        .map(|result| {
            let (case_name, expected) = names
                .get(&result.case_id)
                .cloned()
                .unwrap_or_else(|| (result.case_id.clone(), String::new()));
            ReportRow { result, case_name, expected }
        })
        .collect()
}

fn report_rows_to_json(rows: &[ReportRow]) -> Vec<Value> {
    rows.iter()
        .map(|r| {
            json!({
                "id": r.result.id,
                "case_id": r.result.case_id,
                "case_name": r.case_name,
                "seq": r.result.seq,
                "session_id": r.result.session_id,
                "answer": r.result.answer,
                "judge": r.result.judge,
                "passed": r.result.passed,
                "detail": r.result.detail,
                "manual_note": r.result.manual_note,
                "duration_ms": r.result.duration_ms,
                "usage": r.result.usage,
                "expected": r.expected,
            })
        })
        .collect()
}

async fn bench_run_detail(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let run = db
        .bench_run_get(&id)?
        .ok_or_else(|| ApiError::bad(anyhow!("运行不存在：{id}")))?;
    let results = db.bench_result_list(&id)?;
    let rows = join_report_rows(&db, &run.dataset_id, results);
    Ok(Json(json!({ "run": run, "results": report_rows_to_json(&rows) })))
}

async fn bench_run_delete(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    Ok(Json(json!({ "ok": db.bench_run_delete(&id)? })))
}

async fn bench_run_export(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let run = db
        .bench_run_get(&id)?
        .ok_or_else(|| ApiError::bad(anyhow!("运行不存在：{id}")))?;
    let results = db.bench_result_list(&id)?;
    let rows = join_report_rows(&db, &run.dataset_id, results);
    let bytes = crate::bench::export::run_report(&run, &rows)?;
    let (ascii, encoded) = crate::export::content_disposition(&format!("评测报告-{}", run.name));
    let disposition = format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}.xlsx");
    Ok((
        [
            (CONTENT_TYPE, XLSX_MIME),
            (CONTENT_DISPOSITION, disposition.as_str()),
        ],
        bytes,
    )
        .into_response())
}

#[derive(serde::Deserialize)]
struct BenchCompareRequest {
    run_ids: Vec<String>,
    /// When true, return the aggregated comparison as JSON instead of a file.
    #[serde(default)]
    preview: bool,
}

/// Rows that changed between two runs: skill/MCP versions and model.
fn bench_diff(base: &Value, other: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let get = |v: &Value, key: &str| v.get(key).cloned().unwrap_or(Value::Null);
    if get(base, "model_id") != get(other, "model_id") {
        out.push(json!({
            "label": "模型",
            "from": get(base, "model"), "to": get(other, "model"),
        }));
    }
    for kind in ["skills", "mcp_servers"] {
        let a: Vec<Value> = get(base, kind).as_array().cloned().unwrap_or_default();
        let b: Vec<Value> = get(other, kind).as_array().cloned().unwrap_or_default();
        let mut names: Vec<String> = a
            .iter()
            .chain(b.iter())
            .filter_map(|x| x.get("name").and_then(|n| n.as_str()).map(str::to_string))
            .collect();
        names.sort();
        names.dedup();
        for name in names {
            let va = a.iter().find(|x| x.get("name").and_then(|n| n.as_str()) == Some(name.as_str())).and_then(|x| x.get("version").and_then(|v| v.as_i64()));
            let vb = b.iter().find(|x| x.get("name").and_then(|n| n.as_str()) == Some(name.as_str())).and_then(|x| x.get("version").and_then(|v| v.as_i64()));
            if va != vb {
                let fmt = |v: Option<i64>| match v {
                    Some(0) => "关闭".to_string(),
                    Some(n) => format!("v{n}"),
                    None => "未加载".to_string(),
                };
                let label = if kind == "skills" { "技能" } else { "MCP" };
                out.push(json!({
                    "label": format!("{label} {name}"),
                    "from": fmt(va),
                    "to": fmt(vb),
                }));
            }
        }
    }
    out
}

async fn bench_compare(
    State(state): State<SharedState>, user: CurrentUser,
    Json(req): Json<BenchCompareRequest>,
) -> Result<Response, ApiError> {
    // In-page preview mode: return the aggregated comparison as JSON.
    if req.preview {
        if req.run_ids.is_empty() {
            return Err(ApiError::bad(anyhow!("请至少选择一个运行")));
        }
        let (_, db) = state.workspace_db_for(&user.0).await?;
        let mut summary = Vec::new();
        let mut names: Vec<String> = Vec::new();
        let mut matrix: Vec<Value> = Vec::new();
        for id in &req.run_ids {
            let run = db
                .bench_run_get(id)?
                .ok_or_else(|| ApiError::bad(anyhow!("运行不存在：{id}")))?;
            let results = db.bench_result_list(id)?;
            let rows = join_report_rows(&db, &run.dataset_id, results);
            let cfg: Value = serde_json::from_str(&run.config_json).unwrap_or(Value::Null);
            let caps_json: Value =
                serde_json::from_str(&run.capabilities_json).unwrap_or(Value::Null);
            let (mut tokens, mut dur, mut tools, mut usage_reported) = (0i64, 0i64, 0i64, 0i64);
            for row in &rows {
                let u = row.result.usage;
                tokens += u.total_tokens;
                dur += row.result.duration_ms;
                tools += u.tool_calls;
                if u.reported {
                    usage_reported += 1;
                }
            }
            let n = rows.len().max(1) as f64;
            summary.push(json!({
                "run_id": run.id,
                "name": run.name,
                "model": cfg.get("model_name").and_then(|v| v.as_str()).unwrap_or_else(|| cfg.get("model").and_then(|v| v.as_str()).unwrap_or("-")),
                "model_id": cfg.get("model").and_then(|v| v.as_str()).unwrap_or("-"),
                "role": cfg.get("role").and_then(|v| v.as_str()).unwrap_or("-"),
                "status": run.status,
                "total": run.total,
                "done": run.done,
                "passed": run.passed,
                "failed": run.failed,
                "pending": (run.done - run.passed - run.failed).max(0),
                "pass_rate": if run.done > 0 { run.passed as f64 / run.done as f64 } else { 0.0 },
                "total_tokens": tokens,
                "avg_tokens": (tokens as f64 / n).round() as i64,
                "avg_duration_ms": (dur as f64 / n).round() as i64,
                "tool_calls": tools,
                "usage_coverage": usage_reported,
                "variant_label": cfg.get("variant_label").and_then(|v| v.as_str()).unwrap_or(""),
                "skills": caps_json.get("skills_detail").cloned().unwrap_or(Value::Null),
                "mcp_servers": caps_json.get("mcp_detail").cloned().unwrap_or(Value::Null),
            }));
            for row in &rows {
                if !names.contains(&row.case_name) {
                    names.push(row.case_name.clone());
                }
            }
            matrix.push(json!({
                "run_id": run.id,
                "cells": rows.iter().map(|r| json!({
                    "case": r.case_name,
                    "passed": r.result.passed,
                    "tokens": r.result.usage.total_tokens,
                    "duration_ms": r.result.duration_ms,
                })).collect::<Vec<_>>(),
            }));
        }
        // Which model / capability versions differ from the first selected run
        // — this is the "what am I actually comparing" table.
        let diffs: Vec<Value> = summary
            .iter()
            .skip(1)
            .map(|other| {
                json!({
                    "run_id": other.get("run_id"),
                    "name": other.get("name"),
                    "changes": bench_diff(&summary[0], other),
                })
            })
            .collect();
        return Ok(Json(json!({
            "runs": summary,
            "case_names": names,
            "matrix": matrix,
            "diffs": diffs,
        }))
        .into_response());
    }
    if req.run_ids.len() < 2 {
        return Err(ApiError::bad(anyhow!("至少选择两个运行进行对比")));
    }
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let mut runs = Vec::new();
    for id in &req.run_ids {
        let run = db
            .bench_run_get(id)?
            .ok_or_else(|| ApiError::bad(anyhow!("运行不存在：{id}")))?;
        let results = db.bench_result_list(id)?;
        let rows = join_report_rows(&db, &run.dataset_id, results);
        runs.push((run, rows));
    }
    let bytes = crate::bench::export::compare_report(&runs)?;
    let (ascii, encoded) = crate::export::content_disposition("评测对比");
    let disposition = format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}.xlsx");
    Ok((
        [
            (CONTENT_TYPE, XLSX_MIME),
            (CONTENT_DISPOSITION, disposition.as_str()),
        ],
        bytes,
    )
        .into_response())
}

#[derive(serde::Deserialize)]
struct BenchManualRequest {
    passed: bool,
    note: Option<String>,
}

async fn bench_result_manual(
    State(state): State<SharedState>, user: CurrentUser,
    Path(id): Path<String>,
    Json(req): Json<BenchManualRequest>,
) -> Result<Json<Value>, ApiError> {
    let (_, db) = state.workspace_db_for(&user.0).await?;
    let ok = db.bench_result_set_manual(&id, req.passed, req.note.as_deref().unwrap_or(""))?;
    Ok(Json(json!({ "ok": ok })))
}

/// The tiered-compaction slice shared by `ConfigPatch` and `SettingsPatch`
/// (they are separate request shapes but write the same KV keys).
#[derive(Debug, Default, Clone)]
struct TieredPatch {
    compaction_mode: Option<String>,
    ccr_enabled: Option<bool>,
    ccr_min_tool_tokens: Option<u64>,
    ccr_inline_tokens: Option<u64>,
    compact_nudge_min_usage: Option<f64>,
    compact_nudge_growth_tokens: Option<u64>,
    compact_emergency_usage: Option<f64>,
    compact_preserve_recent_messages: Option<usize>,
    compact_preserve_recent_tokens: Option<u64>,
    compact_promotion_threshold: Option<u32>,
    compact_min_old_gen_blocks: Option<u32>,
}

impl ConfigPatch {
    fn tiered_patch(&self) -> TieredPatch {
        TieredPatch {
            compaction_mode: self.compaction_mode.clone(),
            ccr_enabled: self.ccr_enabled,
            ccr_min_tool_tokens: self.ccr_min_tool_tokens,
            ccr_inline_tokens: self.ccr_inline_tokens,
            compact_nudge_min_usage: self.compact_nudge_min_usage,
            compact_nudge_growth_tokens: self.compact_nudge_growth_tokens,
            compact_emergency_usage: self.compact_emergency_usage,
            compact_preserve_recent_messages: self.compact_preserve_recent_messages,
            compact_preserve_recent_tokens: self.compact_preserve_recent_tokens,
            compact_promotion_threshold: self.compact_promotion_threshold,
            compact_min_old_gen_blocks: self.compact_min_old_gen_blocks,
        }
    }
}

impl SettingsPatch {
    fn tiered_patch(&self) -> TieredPatch {
        TieredPatch {
            compaction_mode: self.compaction_mode.clone(),
            ccr_enabled: self.ccr_enabled,
            ccr_min_tool_tokens: self.ccr_min_tool_tokens,
            ccr_inline_tokens: self.ccr_inline_tokens,
            compact_nudge_min_usage: self.compact_nudge_min_usage,
            compact_nudge_growth_tokens: self.compact_nudge_growth_tokens,
            compact_emergency_usage: self.compact_emergency_usage,
            compact_preserve_recent_messages: self.compact_preserve_recent_messages,
            compact_preserve_recent_tokens: self.compact_preserve_recent_tokens,
            compact_promotion_threshold: self.compact_promotion_threshold,
            compact_min_old_gen_blocks: self.compact_min_old_gen_blocks,
        }
    }
}

/// Validate and clamp the tiered-compaction fields of a settings patch and hand
/// every accepted `(key, value)` to `write`. Unknown modes are rejected (the
/// user must see why nothing switched); numbers are clamped into ranges where
/// a bad value would silently disable folding (e.g. a growth cadence of 0) or
/// put the pressure band below the fold floor.
fn apply_tiered_patch(
    patch: &TieredPatch,
    mut write: impl FnMut(&str, String) -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    use crate::protocol::normalize_compaction_mode;
    let ratio = |value: f64| value.clamp(0.05, 0.98);
    if let Some(mode) = patch.compaction_mode.as_deref() {
        let mode = normalize_compaction_mode(mode)
            .ok_or_else(|| format!("未知的压缩模式：{mode}（可选 mask_summary / tiered）"))?;
        write("compaction_mode", mode)?;
    }
    if let Some(value) = patch.ccr_enabled {
        write("ccr_enabled", value.to_string())?;
    }
    if let Some(value) = patch.ccr_min_tool_tokens {
        write("ccr_min_tool_tokens", value.clamp(500, 200_000).to_string())?;
    }
    if let Some(value) = patch.ccr_inline_tokens {
        write("ccr_inline_tokens", value.clamp(500, 200_000).to_string())?;
    }
    if let Some(value) = patch.compact_nudge_min_usage {
        write("compact_nudge_min_usage", ratio(value).to_string())?;
    }
    if let Some(value) = patch.compact_nudge_growth_tokens {
        write("compact_nudge_growth_tokens", value.clamp(5_000, 500_000).to_string())?;
    }
    if let Some(value) = patch.compact_emergency_usage {
        write("compact_emergency_usage", ratio(value).to_string())?;
    }
    if let Some(value) = patch.compact_preserve_recent_messages {
        write("compact_preserve_recent_messages", value.clamp(1, 20).to_string())?;
    }
    if let Some(value) = patch.compact_preserve_recent_tokens {
        write("compact_preserve_recent_tokens", value.clamp(500, 100_000).to_string())?;
    }
    if let Some(value) = patch.compact_promotion_threshold {
        write("compact_promotion_threshold", value.clamp(1, 50).to_string())?;
    }
    if let Some(value) = patch.compact_min_old_gen_blocks {
        write("compact_min_old_gen_blocks", value.clamp(1, 20).to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tiered_patch_tests {
    use super::*;

    fn collect(patch: &TieredPatch) -> (std::collections::HashMap<String, String>, Option<String>) {
        let mut out = std::collections::HashMap::new();
        let err = apply_tiered_patch(patch, |key, value| {
            out.insert(key.to_string(), value);
            Ok(())
        })
        .err();
        (out, err)
    }

    fn patch() -> TieredPatch {
        TieredPatch::default()
    }

    #[test]
    fn accepts_known_modes_and_rejects_typos() {
        let mut p = patch();
        p.compaction_mode = Some("tiered".into());
        let (out, err) = collect(&p);
        assert!(err.is_none());
        assert_eq!(out.get("compaction_mode").map(String::as_str), Some("tiered"));

        let mut p = patch();
        p.compaction_mode = Some("tierd".into());
        let (out, err) = collect(&p);
        assert!(err.is_some());
        assert!(out.is_empty(), "a rejected patch must not write anything");
    }

    #[test]
    fn numbers_are_clamped_into_safe_ranges() {
        let mut p = patch();
        p.compact_nudge_min_usage = Some(0.0);
        p.compact_emergency_usage = Some(3.0);
        p.compact_nudge_growth_tokens = Some(1);
        p.ccr_min_tool_tokens = Some(0);
        p.compact_preserve_recent_messages = Some(0);
        let (out, err) = collect(&p);
        assert!(err.is_none());
        assert_eq!(out["compact_nudge_min_usage"], "0.05");
        assert_eq!(out["compact_emergency_usage"], "0.98");
        assert_eq!(out["compact_nudge_growth_tokens"], "5000");
        assert_eq!(out["ccr_min_tool_tokens"], "500");
        assert_eq!(out["compact_preserve_recent_messages"], "1");
    }

    #[test]
    fn an_empty_patch_writes_nothing() {
        let (out, err) = collect(&patch());
        assert!(err.is_none());
        assert!(out.is_empty());
    }
}
