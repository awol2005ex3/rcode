//! Wire protocol shared by the axum server and the browser client.
//!
//! The session log is an append-only sequence of `WireEvent`s (one JSON object
//! per line), which is the dsh-style replayable event stream. `rpi-agent`'s
//! `AgentEvent` is deliberately not `Serialize`, so `session.rs` maps it into
//! this envelope before broadcasting / persisting.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireEvent {
    pub seq: u64,
    pub ts: i64,
    #[serde(rename = "type")]
    pub kind: String,
    pub payload: Value,
}

impl WireEvent {
    pub fn new(seq: u64, kind: impl Into<String>, payload: Value) -> Self {
        Self {
            seq,
            ts: now_ms(),
            kind: kind.into(),
            payload,
        }
    }
}

pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub title: String,
    pub created_at: i64,
    pub provider: String,
    pub model: String,
    /// Id of the row in the global `workspaces` table this session belongs to.
    pub workspace_id: String,
    /// Absolute workspace path at creation time.
    pub workspace: String,
}

/// Effective runtime config, resolved from the global SQLite DB: the currently
/// selected row of `models` + `workspaces` + the misc `config` KV table.
/// It is an in-memory projection, never persisted as a whole.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// "faux" (offline demo) or "openai" (any OpenAI-compatible endpoint).
    pub provider: String,
    pub model_id: String,
    pub base_url: String,
    pub api_key: String,
    pub workspace: String,
    pub system_prompt: String,
    pub auto_approve: bool,
    /// Seconds allowed from sending a request to the first model event.
    /// Exceeding it aborts the run and surfaces an `error` wire event.
    pub connect_timeout_secs: u64,
    /// Maximum silence (seconds) between streamed model events.
    pub stream_idle_timeout_secs: u64,
    /// Extra attempts after an overload-style failure (429 / 408 / 409 / 5xx).
    /// `0` disables retrying entirely.
    pub retry_max_attempts: u32,
    /// Fixed wait (seconds) between two attempts.
    pub retry_interval_secs: u64,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            provider: "faux".into(),
            model_id: "deepseek-chat".into(),
            base_url: "https://api.deepseek.com/v1".into(),
            api_key: String::new(),
            workspace: String::new(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.into(),
            auto_approve: false,
            connect_timeout_secs: DEFAULT_CONNECT_TIMEOUT_SECS,
            stream_idle_timeout_secs: DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            retry_max_attempts: DEFAULT_RETRY_MAX_ATTEMPTS,
            retry_interval_secs: DEFAULT_RETRY_INTERVAL_SECS,
        }
    }
}

pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_STREAM_IDLE_TIMEOUT_SECS: u64 = 90;
pub const DEFAULT_RETRY_MAX_ATTEMPTS: u32 = 3;
pub const DEFAULT_RETRY_INTERVAL_SECS: u64 = 5;
pub const MAX_RETRY_MAX_ATTEMPTS: u32 = 20;

/// Keep user-supplied timeouts inside a usable range; `0` means "use default".
pub fn clamp_timeout_secs(value: u64, fallback: u64) -> u64 {
    if value == 0 {
        fallback
    } else {
        value.clamp(1, 1800)
    }
}

/// `0` is a meaningful value here (retry disabled), so it is not a fallback.
pub fn clamp_retry_attempts(value: u32) -> u32 {
    value.min(MAX_RETRY_MAX_ATTEMPTS)
}

pub fn clamp_retry_interval_secs(value: u64) -> u64 {
    if value == 0 {
        DEFAULT_RETRY_INTERVAL_SECS
    } else {
        value.clamp(1, 600)
    }
}

pub const DEFAULT_SYSTEM_PROMPT: &str = "You are rcode, a coding agent working inside a local workspace.\n\
Be concise and concrete. Inspect files before changing them, prefer small edits, and explain what you changed.\n\
Tools: read, write, edit, grep, find, ls, plus one platform-specific command tool. Paths are relative to the workspace root.\n\
Never claim a change was made unless the corresponding tool call succeeded.";

pub fn mask_key(key: &str) -> String {
    if key.is_empty() {
        return String::new();
    }
    let tail: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("sk-••••••••{tail}")
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigView {
    pub provider: String,
    pub model_id: String,
    pub base_url: String,
    pub api_key_set: bool,
    pub api_key_masked: String,
    pub workspace: String,
    pub system_prompt: String,
    pub auto_approve: bool,
    pub env_addr: String,
}

impl ConfigView {
    pub fn from_config(c: &AppConfig, addr: &str) -> Self {
        let masked = mask_key(&c.api_key);
        Self {
            provider: c.provider.clone(),
            model_id: c.model_id.clone(),
            base_url: c.base_url.clone(),
            api_key_set: !c.api_key.is_empty(),
            api_key_masked: masked,
            workspace: c.workspace.clone(),
            system_prompt: c.system_prompt.clone(),
            auto_approve: c.auto_approve,
            env_addr: addr.to_string(),
        }
    }
}

/// Legacy `/api/config` patch: only misc KV settings. Model and workspace
/// profiles are managed through `/api/settings`.
#[derive(Debug, Default, Deserialize)]
pub struct ConfigPatch {
    pub system_prompt: Option<String>,
    pub auto_approve: Option<bool>,
    pub connect_timeout_secs: Option<u64>,
    pub stream_idle_timeout_secs: Option<u64>,
    pub retry_max_attempts: Option<u32>,
    pub retry_interval_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct CreateSessionRequest {
    pub title: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RenameSessionRequest {
    pub title: String,
}

#[derive(Debug, Deserialize)]
pub struct PromptRequest {
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct ApproveRequest {
    pub request_id: String,
    pub allow: bool,
}

#[derive(Debug, Deserialize)]
pub struct SinceQuery {
    pub since: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct PathQuery {
    pub path: Option<String>,
}

// ---------------------------------------------------------------------------
// settings: rows of the global config.sqlite
// ---------------------------------------------------------------------------

/// One selectable model profile (`models` table). `api_key` is only sent to
/// the server, never back to the browser; empty means "keep stored value".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub provider: String,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default)]
    pub created_at: i64,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelView {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub model_id: String,
    pub base_url: String,
    pub api_key_set: bool,
    pub api_key_masked: String,
    pub enabled: bool,
    pub sort_order: i64,
    pub created_at: i64,
}

impl ModelView {
    pub fn from_config(m: &ModelConfig) -> Self {
        Self {
            id: m.id.clone(),
            name: m.name.clone(),
            provider: m.provider.clone(),
            model_id: m.model_id.clone(),
            base_url: m.base_url.clone(),
            api_key_set: !m.api_key.is_empty(),
            api_key_masked: mask_key(&m.api_key),
            enabled: m.enabled,
            sort_order: m.sort_order,
            created_at: m.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub last_used_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsView {
    pub models: Vec<ModelView>,
    pub workspaces: Vec<WorkspaceConfig>,
    pub active_model_id: String,
    pub active_workspace_id: String,
    pub system_prompt: String,
    pub auto_approve: bool,
    pub connect_timeout_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub retry_max_attempts: u32,
    pub retry_interval_secs: u64,
}

/// Whole-settings replacement: the browser sends the complete lists back.
/// `None` fields keep their current value.
#[derive(Debug, Deserialize)]
pub struct SettingsPatch {
    pub models: Vec<ModelConfig>,
    pub workspaces: Vec<WorkspaceConfig>,
    pub active_model_id: Option<String>,
    pub active_workspace_id: Option<String>,
    pub system_prompt: Option<String>,
    pub auto_approve: Option<bool>,
    pub connect_timeout_secs: Option<u64>,
    pub stream_idle_timeout_secs: Option<u64>,
    pub retry_max_attempts: Option<u32>,
    pub retry_interval_secs: Option<u64>,
}
