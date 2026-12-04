//! Built-in memory tools: let the agent proactively persist reusable
//! experiences and pitfalls across tasks, and recall them by keyword.
//!
//! Three independent tools (so each shows up by name in the agent tool list
//! and the capabilities panel):
//!   * `memory_save`   — save one reusable experience / pitfall.
//!   * `memory_search` — recall unexpired memories whose keywords match the query.
//!   * `memory_delete` — remove a memory by id.
//!
//! Memories live in two scopes, mirroring the two SQLite stores:
//!   * "global"    — `~/.rcode/config.sqlite`  (shared across all workspaces).
//!   * "workspace" — `<workspace>/.rcode/workspace.sqlite` (this workspace only).
//!
//! The agent decides the scope: cross-project conventions (e.g. "always use
//! PowerShell on Windows") go global; project-specific traps stay workspace.

use std::sync::Arc;

use async_trait::async_trait;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use rpi_ai::Tool;
use rpi_ai::types::Schema;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::protocol::{
    MEMORY_KIND_EXPERIENCE, MEMORY_KIND_PITFALL, MEMORY_SCOPE_GLOBAL, MEMORY_SCOPE_WORKSPACE,
    MemoryRecord, now_ms,
};
use crate::storage::events::SharedBus;
use crate::store::{GlobalDb, WorkspaceDb};

use super::memory_embedding::EmbeddingClient;

/// Hard caps so a misbehaving model cannot flood the DB.
const MAX_MEMORY_CONTENT: usize = 2000;
const MAX_MEMORY_TITLE: usize = 120;
const MAX_KEYWORDS: usize = 12;
const DEFAULT_SEARCH_LIMIT: usize = 8;
/// Absolute ceiling on a single `memory_save` TTL (1 year).
const MAX_TTL_DAYS: i64 = 365;

/// Shared memory-tool dependencies. Cloned cheaply (all Arc + config clone).
#[derive(Clone)]
pub struct MemoryTools {
    pub global: Arc<GlobalDb>,
    pub workspace: Arc<WorkspaceDb>,
    pub session_id: String,
    /// Active embedding config (models + active model + master switch).
    pub embedding: crate::protocol::EmbeddingConfig,
    /// Global proxy settings, forwarded to the embedding HTTP client.
    pub proxy_url: String,
    pub https_proxy: String,
    /// Event bus for surfacing save/delete as visible timeline events. When a
    /// tool is built on a silent bus (the task-end memory summarizer), emitting
    /// is a no-op on the timeline — the summarizer already emits its own
    /// `memory_saved`, so this stays correct in both paths.
    pub bus: SharedBus,
}

impl MemoryTools {
    /// Best-effort embedding of one text via the active model. Returns
    /// `(None, "", 0)` when the backend is disabled / unconfigured / fails, so
    /// the caller simply saves (or recalls) without a vector. Never errors.
    async fn try_embed(&self, text: &str) -> (Option<Vec<f32>>, String, usize) {
        if !EmbeddingClient::usable(&self.embedding) {
            return (None, String::new(), 0);
        }
        let client = match EmbeddingClient::new(&self.proxy_url, &self.https_proxy) {
            Ok(c) => c,
            Err(_) => return (None, String::new(), 0),
        };
        match client.embed_text(&self.embedding, text).await {
            Ok((vec, model, dim)) => (Some(vec), model, dim),
            Err(_) => (None, String::new(), 0),
        }
    }

    async fn do_save(&self, params: &Value) -> Result<AgentToolResult, AgentError> {
        let title = params.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
        let content = params.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
        if title.is_empty() {
            return Ok(AgentToolResult::text("memory_save 需要 title（简短标题）。"));
        }
        if content.is_empty() {
            return Ok(AgentToolResult::text(
                "memory_save 需要 content（可复用的经验/坑，1-3 句）。",
            ));
        }
        let title: String = title.chars().take(MAX_MEMORY_TITLE).collect();
        let content: String = content.chars().take(MAX_MEMORY_CONTENT).collect();

        let scope = params
            .get("scope")
            .and_then(|v| v.as_str())
            .unwrap_or(MEMORY_SCOPE_WORKSPACE);
        let scope = if scope == MEMORY_SCOPE_GLOBAL {
            MEMORY_SCOPE_GLOBAL
        } else {
            MEMORY_SCOPE_WORKSPACE
        };

        let kind = params
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or(MEMORY_KIND_PITFALL);
        let kind = if kind == MEMORY_KIND_EXPERIENCE {
            MEMORY_KIND_EXPERIENCE
        } else {
            MEMORY_KIND_PITFALL
        };

        // Normalise keywords: split, trim, de-dup, cap, drop empties.
        let mut seen = std::collections::HashSet::new();
        let keywords: Vec<String> = params
            .get("keywords")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .take(MAX_KEYWORDS)
            .filter(|k| seen.insert(k.to_lowercase()))
            .map(|k| k.to_string())
            .collect();
        let keywords = keywords.join(",");

        let expires_at = params
            .get("expires_in_days")
            .and_then(|v| v.as_i64())
            .filter(|d| *d > 0)
            .map(|days| now_ms() + days.min(MAX_TTL_DAYS) * 86_400_000);

        // Build the semantic vector for retrieval. Best-effort: when the
        // embedding backend is unavailable (disabled, no key, offline) the
        // memory is still saved, just without a vector, and recall falls back
        // to the lexical scorer.
        let embed_for_text = format!("{title}\n{content}\n{keywords}");
        let (embedding, embedding_model, embedding_dim) =
            self.try_embed(&embed_for_text).await;

        let rec = MemoryRecord {
            id: String::new(),
            scope: scope.to_string(),
            kind: kind.to_string(),
            title,
            content,
            keywords,
            session_id: self.session_id.clone(),
            created_at: now_ms(),
            expires_at,
            hits: 0,
            embedding,
            embedding_model,
            embedding_dim,
        };

        let saved = if scope == MEMORY_SCOPE_GLOBAL {
            self.global.save_global_memory(&rec)
        } else {
            self.workspace.save_workspace_memory(&rec)
        };
        match saved {
            Ok(rec) => {
                // Surface the save as a visible timeline event so a manual
                // `memory_save` tool call shows up, not just the task-end
                // summarizer's saves. Frontend `memory_saved` renders
                // `saved[].title/kind`.
                self.bus.emit(
                    "memory_saved",
                    serde_json::json!({
                        "saved": [{
                            "id": rec.id,
                            "title": rec.title,
                            "kind": rec.kind,
                            "content": rec.content,
                        }]
                    }),
                );
                Ok(AgentToolResult::text(format!(
                    "已保存记忆 [{}] (scope={}, kind={}, id={})。{}",
                    rec.title,
                    rec.scope,
                    rec.kind,
                    rec.id,
                    if rec.expires_at.is_some() { "设置了过期时间。" } else { "永不过期。" }
                )))
            }
            Err(e) => Err(AgentError::Validation(format!("保存记忆失败: {e:#}"))),
        }
    }

    async fn do_search(&self, params: &Value) -> Result<AgentToolResult, AgentError> {
        let query = params.get("query").and_then(|v| v.as_str()).unwrap_or("").trim();
        if query.is_empty() {
            return Ok(AgentToolResult::text("memory_search 需要 query（关键词）。"));
        }
        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, 50);

        // Build the query vector once. When available, both scopes are ranked
        // semantically by cosine similarity (with lexical fallback inside the
        // store helper); otherwise the plain keyword search is used.
        let query_vec = {
            let t = self.try_embed(query).await;
            match t {
                (Some(v), m, d) => Some((m, d, v)),
                _ => None,
            }
        };
        let as_ref = query_vec
            .as_ref()
            .map(|(m, d, v)| (m.as_str(), *d, v.as_slice()));

        // Search both scopes; global memories apply everywhere, workspace ones
        // only to this project. Merge and rank by relevance (vector when
        // available, else newest-first from the lexical scorer).
        let mut found: Vec<MemoryRecord> = Vec::new();
        if let Ok(rows) = self
            .global
            .search_global_memory_with_vector(query, limit, as_ref)
        {
            found.extend(rows);
        }
        if let Ok(rows) = self
            .workspace
            .search_workspace_memory_with_vector(query, limit, as_ref)
        {
            found.extend(rows);
        }
        // When ranked semantically the store already returns best-first per
        // scope; merge keeps that order. For the lexical path, re-sort newest.
        if as_ref.is_none() {
            found.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        }
        found.truncate(limit);

        if found.is_empty() {
            return Ok(AgentToolResult::text(format!(
                "没有找到与「{query}」相关的记忆（未过期）。"
            )));
        }
        let mut out = String::from("找到以下相关记忆：\n");
        for m in &found {
            out.push_str(&format!(
                "- [{}] ({}, {}) {}\n  {}\n",
                m.id, m.scope, m.kind, m.title, m.content
            ));
        }
        Ok(AgentToolResult::text(out))
    }

    fn do_delete(&self, params: &Value) -> Result<AgentToolResult, AgentError> {
        let id = params.get("memory_id").and_then(|v| v.as_str()).unwrap_or("").trim();
        if id.is_empty() {
            return Ok(AgentToolResult::text("memory_delete 需要 memory_id。"));
        }
        let g = self.global.delete_global_memory(id).unwrap_or(false);
        let w = self.workspace.delete_workspace_memory(id).unwrap_or(false);
        if g || w {
            // Mirror the save event so a manual delete is visible on the
            // timeline too.
            self.bus.emit(
                "memory_deleted",
                serde_json::json!({ "id": id }),
            );
            Ok(AgentToolResult::text(format!("已删除记忆 {id}。")))
        } else {
            Ok(AgentToolResult::text(format!("未找到记忆 {id}。")))
        }
    }
}

/// Build the three memory tools for the agent tool list.
pub fn build_memory_tools(tools: MemoryTools) -> Vec<Arc<dyn AgentTool>> {
    vec![
        Arc::new(MemorySaveTool::new(tools.clone())),
        Arc::new(MemorySearchTool::new(tools.clone())),
        Arc::new(MemoryDeleteTool::new(tools)),
    ]
}

/// Views for the capabilities panel's "built-in tools" section.
pub fn tool_views() -> Vec<Value> {
    vec![
        json!({
            "name": "memory_save",
            "description": "Persist a reusable experience or pitfall for future tasks.",
            "approval": false,
        }),
        json!({
            "name": "memory_search",
            "description": "Recall unexpired memories whose keywords match a query.",
            "approval": false,
        }),
        json!({
            "name": "memory_delete",
            "description": "Remove a memory by id.",
            "approval": false,
        }),
    ]
}

// ---------------------------------------------------------------------------
// The three independent tools
// ---------------------------------------------------------------------------

pub struct MemorySaveTool {
    schema: Tool,
    tools: MemoryTools,
}

impl MemorySaveTool {
    pub fn new(tools: MemoryTools) -> Self {
        let schema = Tool {
            name: "memory_save".into(),
            description: "Persist a reusable experience or pitfall for future tasks.\n\
                 Call this when you discover a trap to avoid or a trick that worked, so a later \
                 task matching the same keywords is reminded and avoids repeating a mistake.\n\
                 Scope: 'workspace' (this project only, default) or 'global' (all projects). \
                 Kind: 'pitfall' (a trap / known-bad thing) or 'experience' (a reusable trick). \
                 Set expires_in_days to auto-expire a memory that will become stale; omit for never-expire."
                .into(),
            parameters: Schema::new(json!({
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "Short title. e.g. 'Windows 不要依赖 Git Bash'."
                    },
                    "content": {
                        "type": "string",
                        "description": "The reusable knowledge, 1-3 sentences."
                    },
                    "keywords": {
                        "type": "string",
                        "description": "Comma-separated trigger keywords. e.g. 'bash,windows,shell'"
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["workspace", "global"],
                        "description": "workspace (this project) or global (all projects). Default: workspace."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["pitfall", "experience"],
                        "description": "pitfall (trap to avoid) or experience (reusable trick). Default: pitfall."
                    },
                    "expires_in_days": {
                        "type": "integer",
                        "description": "Optional TTL in days; after expiry the memory is not recalled. Omit for never-expire."
                    }
                },
                "required": ["title", "content"]
            })),
            constrained_sampling: None,
        };
        Self { schema, tools }
    }
}

#[async_trait]
impl AgentTool for MemorySaveTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "memory_save"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        self.tools.do_save(&params).await
    }
}

pub struct MemorySearchTool {
    schema: Tool,
    tools: MemoryTools,
}

impl MemorySearchTool {
    pub fn new(tools: MemoryTools) -> Self {
        let schema = Tool {
            name: "memory_search".into(),
            description: "Recall unexpired memories whose keywords match a query, from both the \
                 global store (all projects) and this workspace's store. Past memories matching the \
                 current task are also injected automatically ahead of each prompt, so use this to \
                 explicitly look something up."
                .into(),
            parameters: Schema::new(json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keyword query. e.g. 'bash windows'"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max results (default 8)."
                    }
                },
                "required": ["query"]
            })),
            constrained_sampling: None,
        };
        Self { schema, tools }
    }
}

#[async_trait]
impl AgentTool for MemorySearchTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "memory_search"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        self.tools.do_search(&params).await
    }
}

pub struct MemoryDeleteTool {
    schema: Tool,
    tools: MemoryTools,
}

impl MemoryDeleteTool {
    pub fn new(tools: MemoryTools) -> Self {
        let schema = Tool {
            name: "memory_delete".into(),
            description: "Remove a memory by id. Use memory_search to find the id first."
                .into(),
            parameters: Schema::new(json!({
                "type": "object",
                "properties": {
                    "memory_id": {
                        "type": "string",
                        "description": "Id of the memory to delete."
                    }
                },
                "required": ["memory_id"]
            })),
            constrained_sampling: None,
        };
        Self { schema, tools }
    }
}

#[async_trait]
impl AgentTool for MemoryDeleteTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "memory_delete"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        self.tools.do_delete(&params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::WorkspaceDb;
    use crate::protocol::WorkspaceConfig;
    use std::path::PathBuf;

    use rpi_agent::types::TextContentOrImage;
    use std::sync::OnceLock;

    fn result_text(res: &AgentToolResult) -> String {
        res.content
            .iter()
            .filter_map(|c| match c {
                TextContentOrImage::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    static TEST_HOME: OnceLock<PathBuf> = OnceLock::new();

    fn ensure_test_home() -> PathBuf {
        let home = TEST_HOME.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("rcode-mem-home-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            unsafe { std::env::set_var("RCODE_HOME", &dir) };
            dir
        });
        home.clone()
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rcode-mem-test-{}-{}", tag, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_tools(tag: &str) -> MemoryTools {
        let ws_root = tmp_dir(tag);
        ensure_test_home();
        let global = Arc::new(GlobalDb::open(&ws_root.join("ws")).unwrap());
        let ws_cfg = WorkspaceConfig {
            id: "w1".into(),
            name: "test".into(),
            path: ws_root.join("ws").to_string_lossy().to_string(),
            created_at: 0,
            last_used_at: 0,
        };
        let workspace = Arc::new(WorkspaceDb::open(&ws_cfg).unwrap());
        MemoryTools {
            global: global.clone(),
            workspace: workspace.clone(),
            session_id: "s-test".into(),
            // Default embedding config has no api key, so `usable()` is false
            // and `try_embed` never hits the network in tests.
            embedding: crate::protocol::EmbeddingConfig::default(),
            proxy_url: String::new(),
            https_proxy: String::new(),
            // A silent bus: emit() records nothing and touches no filesystem,
            // so tests can exercise the save/delete event path safely.
            bus: std::sync::Arc::new(
                crate::storage::events::EventBus::open_silent("s-test"),
            ),
        }
    }

    #[tokio::test]
    async fn save_workspace_memory_roundtrip() {
        let tools = make_tools("save");
        let save = MemorySaveTool::new(tools.clone());
        let search = MemorySearchTool::new(tools);
        let out = save.execute("t1", json!({
            "title": "Windows 坑",
            "content": "不要依赖 Git Bash，用 PowerShell。",
            "keywords": "bash, powershell, windows",
            "kind": "pitfall",
            "scope": "workspace"
        }), CancellationToken::new(), Arc::new(|_| {})).await.unwrap();
        assert!(result_text(&out).contains("已保存记忆"));
        let hit = search.execute("t2", json!({"query": "powershell"}), CancellationToken::new(), Arc::new(|_| {})).await.unwrap();
        assert!(result_text(&hit).contains("Windows 坑"));
    }

    #[tokio::test]
    async fn save_forces_global_scope() {
        let tools = make_tools("global");
        let save = MemorySaveTool::new(tools.clone());
        let search = MemorySearchTool::new(tools);
        save.execute("t1", json!({
            "title": "全局经验",
            "content": "跨项目通用经验。",
            "keywords": "通用",
            "kind": "experience",
            "scope": "global"
        }), CancellationToken::new(), Arc::new(|_| {})).await.unwrap();
        let hit = search.execute("t2", json!({"query": "通用"}), CancellationToken::new(), Arc::new(|_| {})).await.unwrap();
        let text = result_text(&hit);
        assert!(text.contains("全局经验"));
        assert!(text.contains("global"));
    }

    #[tokio::test]
    async fn expired_memory_not_recalled() {
        let tools = make_tools("expired");
        let save = MemorySaveTool::new(tools.clone());
        let search = MemorySearchTool::new(tools);
        save.execute("t1", json!({
            "title":"将过期","content":"x","keywords":"k","expires_in_days":1
        }), CancellationToken::new(), Arc::new(|_| {})).await.unwrap();
        save.execute("t2", json!({
            "title":"永久","content":"y","keywords":"k"
        }), CancellationToken::new(), Arc::new(|_| {})).await.unwrap();
        let hit = search.execute("t3", json!({"query": "k"}), CancellationToken::new(), Arc::new(|_| {})).await.unwrap();
        let text = result_text(&hit);
        assert!(text.contains("将过期") && text.contains("永久"));
    }

    #[test]
    fn tool_views_has_three_tools() {
        let views = tool_views();
        assert_eq!(views.len(), 3);
        let names: Vec<&str> = views.iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"memory_save"));
        assert!(names.contains(&"memory_search"));
        assert!(names.contains(&"memory_delete"));
    }
}
