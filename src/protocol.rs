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
    pub workspace: String,
}

/// Host configuration. `api_key` lives on disk under `.rcode/config.json` and
/// is never echoed back to the browser (only a masked hint is returned).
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
        }
    }
}

pub const DEFAULT_SYSTEM_PROMPT: &str = "You are rcode, a coding agent working inside a local workspace.\n\
Be concise and concrete. Inspect files before changing them, prefer small edits, and explain what you changed.\n\
Tools: read, write, edit, grep, find, ls, plus one platform-specific command tool. Paths are relative to the workspace root.\n\
Never claim a change was made unless the corresponding tool call succeeded.";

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
        let masked = if c.api_key.is_empty() {
            String::new()
        } else {
            let tail: String = c.api_key.chars().rev().take(4).collect::<Vec<_>>()
                .into_iter().rev().collect();
            format!("sk-••••••••{}", tail)
        };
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

/// Partial update: `None` keeps the previous value. An empty `api_key` means
/// "keep the stored key"; send `api_key: "-"` to explicitly clear it.
#[derive(Debug, Default, Deserialize)]
pub struct ConfigPatch {
    pub provider: Option<String>,
    pub model_id: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub workspace: Option<String>,
    pub system_prompt: Option<String>,
    pub auto_approve: Option<bool>,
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
