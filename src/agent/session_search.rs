//! `session_search` — the model-facing half of session full-text search.
//!
//! Ports dsh's `@deepseek-ai/dsh-tool-session-query` (`session_search` /
//! `session_event_search`) onto rcode's own derived index in
//! `storage/search.rs`. One tool, two scopes:
//!
//!   * `workspace` (default) — every *other* session in this session's
//!     workspace, best hit per session, ranked. Results are workspace-scoped
//!     and cursor-free, exactly like dsh's tool, and the caller session is
//!     always omitted (it already has that context).
//!   * `session` — every match inside the *calling* session, so a long
//!     transcript can be re-read for one detail without paging the timeline.
//!
//! The tool only ever sees the `WorkspaceDb` its session was created with, so
//! cross-workspace and cross-user leakage is impossible by construction
//! (invariant 18 / 35): the API layer owns those filters for the browser.

use std::sync::Arc;

use async_trait::async_trait;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use rpi_ai::Tool;
use rpi_ai::types::Schema;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::storage::search::{self, FIELD_NAMES};
use crate::store::WorkspaceDb;

pub const TOOL_NAME: &str = "session_search";

/// Model-facing result page bound (dsh's `maxLimit` is 1000; a transcript does
/// not need more and every extra hit costs output tokens).
const MAX_LIMIT: usize = 40;
const DEFAULT_LIMIT: usize = 12;

pub struct SessionSearchTool {
    schema: Tool,
    store: Arc<WorkspaceDb>,
    session_id: String,
}

impl SessionSearchTool {
    pub fn new(store: &Arc<WorkspaceDb>, session_id: String) -> Self {
        let schema = Tool {
            name: TOOL_NAME.into(),
            description: "Full-text search over this workspace's session history — titles, user \
                          prompts, assistant replies, thinking and tool calls — plus an optional \
                          search inside the current session. Use it to recover something decided \
                          or typed earlier instead of re-reading the timeline. Every term must \
                          appear in one field (quote a span for a phrase). Results are plain text \
                          with the session id, the matched field and an excerpt; follow a useful \
                          hit with a normal read of that session."
                .into(),
            parameters: Schema::new(json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search text. Whitespace-separated terms are ANDed; \"quotes\" match a phrase."
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["workspace", "session"],
                        "description": "workspace = other sessions in this workspace (default); session = inside the current session only."
                    },
                    "fields": {
                        "type": "array",
                        "items": { "type": "string", "enum": FIELD_NAMES.iter().map(|f| f.to_string()).collect::<Vec<_>>() },
                        "description": "Optional field filter. Default: title, prompt, response, thinking, tool_call. Pass tool_result to search tool output too."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Optional maximum number of hits (default 12, max 40)."
                    }
                },
                "required": ["query"]
            })),
            constrained_sampling: None,
        };
        Self {
            schema,
            store: store.clone(),
            session_id,
        }
    }

}

/// The whole tool body. Free function so `execute` can hand it to
/// `spawn_blocking`: catching the derived index up is synchronous SQLite work
/// (up to `INDEX_BATCH_ROWS` event rows on a cold index) and must not sit on a
/// tokio worker thread.
fn run_search(
    store: &WorkspaceDb,
    session_id: &str,
    params: &Value,
) -> Result<AgentToolResult, AgentError> {
    let query = params.get("query").and_then(Value::as_str).unwrap_or("");
    if query.trim().is_empty() {
        return Ok(AgentToolResult::text("session_search 需要非空的 query。"));
    }
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, MAX_LIMIT))
        .unwrap_or(DEFAULT_LIMIT);
    let fields = params
        .get("fields")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .and_then(|names| search::field_ids(&names));
    let scope = params.get("scope").and_then(Value::as_str).unwrap_or("workspace");
    if scope != "workspace" && scope != "session" {
        return Ok(AgentToolResult::text(
            "session_search 的 scope 只能是 workspace 或 session。",
        ));
    }
    let answer = if scope == "session" {
        store
            .search_session(session_id, query, fields.as_deref(), limit)
            .map_err(|err| AgentError::Validation(format!("会话搜索失败：{err:#}")))?
    } else {
        let filter = search::Filter {
            only: None,
            exclude: &[session_id.to_string()],
            fields: fields.as_deref(),
            limit,
        };
        store
            .search_sessions(query, &filter)
            .map_err(|err| AgentError::Validation(format!("会话搜索失败：{err:#}")))?
    };
    if answer.items.is_empty() {
        return Ok(AgentToolResult::text(if scope == "session" {
            format!("本会话里没有匹配「{}」的内容。", query.trim())
        } else {
            "没有找到匹配的历史会话。".to_string()
        }));
    }
    let mut out = String::new();
    if !answer.complete {
        out.push_str("（索引尚未覆盖全部历史，以下来自已索引部分）\n");
    }
    for (index, hit) in answer.items.iter().enumerate() {
        out.push_str(&format!(
            "{}. {} — {}\n   session {} · seq {} · {} · 匹配字段 {}\n   {}\n",
            index + 1,
            hit.session_id,
            hit.title,
            hit.session_id,
            hit.seq,
            stamp(hit.time),
            hit.field,
            hit.snippet,
        ));
    }
    Ok(AgentToolResult::text(out.trim_end().to_string()))
}

/// `unix ms → "2026-01-01 08:00"` in the local zone, so a hit can be placed in
/// time without the model having to convert an epoch.
fn stamp(time: i64) -> String {
    chrono::DateTime::from_timestamp(time.div_euclid(1000), 0)
        .map(|utc| utc.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| time.to_string())
}

#[async_trait]
impl AgentTool for SessionSearchTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        TOOL_NAME
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let store = self.store.clone();
        let session_id = self.session_id.clone();
        tokio::task::spawn_blocking(move || run_search(&store, &session_id, &params))
            .await
            .map_err(|err| AgentError::Validation(format!("会话搜索任务失败：{err}")))?
    }
}
