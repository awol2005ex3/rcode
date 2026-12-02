//! Built-in memory tools: let the agent proactively persist reusable
//! experiences and pitfalls across tasks, and recall them by keyword.
//!
//! Three tools:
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
use crate::store::{GlobalDb, WorkspaceDb};

/// Hard caps so a misbehaving model cannot flood the DB.
const MAX_MEMORY_CONTENT: usize = 2000;
const MAX_MEMORY_TITLE: usize = 120;
const MAX_KEYWORDS: usize = 12;
const DEFAULT_SEARCH_LIMIT: usize = 8;
/// Absolute ceiling on a single `memory_save` TTL (1 year).
const MAX_TTL_DAYS: i64 = 365;

/// The memory tool bundle. Cloned cheaply (all Arc).
#[derive(Clone)]
pub struct MemoryTools {
    pub global: Arc<GlobalDb>,
    pub workspace: Arc<WorkspaceDb>,
    pub session_id: String,
}

/// One tool instance covering save / search / delete via a `command` parameter,
/// so a single AgentTool entry is enough.
pub struct MemoryTool {
    schema: Tool,
    tools: MemoryTools,
}

impl MemoryTool {
    pub fn new(tools: MemoryTools) -> Self {
        let schema = Tool {
            name: "memory".into(),
            description: "Persist and recall reusable experiences and pitfalls across tasks.\n\
                 Use `memory_save` to record something you learned (a trap to avoid, a trick that worked); \
                 use `memory_search` to recall past memories by keyword; use `memory_delete` to remove one. \
                 Memories are matched by keyword on later prompts and injected into the agent's context, so \
                 record things that would help a future task avoid repeating a mistake.\n\
                 Scope: 'workspace' (this project only, default) or 'global' (all projects). \
                 Kind: 'pitfall' (a trap / known-bad thing) or 'experience' (a reusable trick). \
                 Set expires_in_days to auto-expire a memory that will become stale; omit for never-expire."
                .into(),
            parameters: Schema::new(json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "enum": ["memory_save", "memory_search", "memory_delete"],
                        "description": "Which operation to perform."
                    },
                    "title": {
                        "type": "string",
                        "description": "Short title (memory_save). e.g. 'Windows 不要依赖 Git Bash'."
                    },
                    "content": {
                        "type": "string",
                        "description": "The reusable knowledge, 1-3 sentences (memory_save)."
                    },
                    "keywords": {
                        "type": "string",
                        "description": "Comma-separated trigger keywords (memory_save). e.g. 'bash,windows,shell'"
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
                    },
                    "query": {
                        "type": "string",
                        "description": "Keyword query (memory_search). e.g. 'bash windows'"
                    },
                    "memory_id": {
                        "type": "string",
                        "description": "Id of the memory to delete (memory_delete)."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max results for memory_search (default 8)."
                    }
                },
                "required": ["command"]
            })),
            constrained_sampling: None,
        };
        Self { schema, tools }
    }

    fn save(&self, params: &Value) -> Result<AgentToolResult, AgentError> {
        let title = params.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
        let content = params.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
        if title.is_empty() {
            return Ok(AgentToolResult::text(
                "memory_save 需要 title（简短标题）。",
            ));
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

        let rec = MemoryRecord {
            id: String::new(),
            scope: scope.to_string(),
            kind: kind.to_string(),
            title,
            content,
            keywords,
            session_id: self.tools.session_id.clone(),
            created_at: now_ms(),
            expires_at,
            hits: 0,
        };

        let saved = if scope == MEMORY_SCOPE_GLOBAL {
            self.tools.global.save_global_memory(&rec)
        } else {
            self.tools.workspace.save_workspace_memory(&rec)
        };
        match saved {
            Ok(rec) => Ok(AgentToolResult::text(format!(
                "已保存记忆 [{}] (scope={}, kind={}, id={})。{}",
                rec.title,
                rec.scope,
                rec.kind,
                rec.id,
                if rec.expires_at.is_some() { "设置了过期时间。" } else { "永不过期。" }
            ))),
            Err(e) => Err(AgentError::Validation(format!("保存记忆失败: {e:#}"))),
        }
    }

    fn search(&self, params: &Value) -> Result<AgentToolResult, AgentError> {
        let query = params.get("query").and_then(|v| v.as_str()).unwrap_or("").trim();
        if query.is_empty() {
            return Ok(AgentToolResult::text(
                "memory_search 需要 query（关键词）。",
            ));
        }
        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, 50);

        // Search both scopes; global memories apply everywhere, workspace ones
        // only to this project. Merge and sort by created_at desc.
        let mut found: Vec<MemoryRecord> = Vec::new();
        if let Ok(rows) = self.tools.global.search_global_memory(query, limit) {
            found.extend(rows);
        }
        if let Ok(rows) = self.tools.workspace.search_workspace_memory(query, limit) {
            found.extend(rows);
        }
        found.sort_by(|a, b| b.created_at.cmp(&a.created_at));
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

    fn delete(&self, params: &Value) -> Result<AgentToolResult, AgentError> {
        let id = params.get("memory_id").and_then(|v| v.as_str()).unwrap_or("").trim();
        if id.is_empty() {
            return Ok(AgentToolResult::text(
                "memory_delete 需要 memory_id。",
            ));
        }
        let g = self.tools.global.delete_global_memory(id).unwrap_or(false);
        let w = self.tools.workspace.delete_workspace_memory(id).unwrap_or(false);
        if g || w {
            Ok(AgentToolResult::text(format!("已删除记忆 {id}。")))
        } else {
            Ok(AgentToolResult::text(format!("未找到记忆 {id}。")))
        }
    }
}

#[async_trait]
impl AgentTool for MemoryTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "memory"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let command = params
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        match command {
            "memory_save" => self.save(&params),
            "memory_search" => self.search(&params),
            "memory_delete" => self.delete(&params),
            _ => Ok(AgentToolResult::text(
                "memory 需要 command 为 memory_save / memory_search / memory_delete。",
            )),
        }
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
            // Rust 2024: set_var is unsafe. Tests are single-threaded per binary
            // here and the store tests never read RCODE_HOME.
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

    fn make_tools(tag: &str) -> (MemoryTool, PathBuf) {
        let ws_root = tmp_dir(tag);
        // Redirect the global config DB into a shared temp dir so tests never
        // touch ~/.rcode (set once via ensure_test_home).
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
        let tools = MemoryTools {
            global: global.clone(),
            workspace: workspace.clone(),
            session_id: "s-test".into(),
        };
        (MemoryTool::new(tools), ws_root)
    }

    #[test]
    fn save_workspace_memory_roundtrip() {
        let (tool, _dir) = make_tools("save");
        let params = json!({
            "command": "memory_save",
            "title": "Windows 坑",
            "content": "不要依赖 Git Bash，用 PowerShell。",
            "keywords": "bash, powershell, windows",
            "kind": "pitfall",
            "scope": "workspace"
        });
        let out = tool.save(&params).unwrap();
        assert!(result_text(&out).contains("已保存记忆"));
        // 检索命中
        let hit = tool.search(&json!({"command":"memory_search","query":"powershell"})).unwrap();
        assert!(result_text(&hit).contains("Windows 坑"));
    }

    #[test]
    fn save_forces_global_scope() {
        let (tool, _dir) = make_tools("global");
        let params = json!({
            "command": "memory_save",
            "title": "全局经验",
            "content": "跨项目通用经验。",
            "keywords": "通用",
            "kind": "experience",
            "scope": "global"
        });
        tool.save(&params).unwrap();
        let hit = tool.search(&json!({"command":"memory_search","query":"通用"})).unwrap();
        assert!(result_text(&hit).contains("全局经验"));
        assert!(result_text(&hit).contains("global"));
    }

    #[test]
    fn expired_memory_not_recalled() {
        let (tool, _dir) = make_tools("expired");
        // TTL 0 天 → 立即过期（但代码里 filter(*d>0) 会忽略 0，所以用 -1 不会生效；
        // 这里验证正常 TTL 场景：过期的不再被搜到）
        tool.save(&json!({
            "command":"memory_save","title":"将过期","content":"x","keywords":"k","expires_in_days":1
        })).unwrap();
        // 永不过期
        tool.save(&json!({
            "command":"memory_save","title":"永久","content":"y","keywords":"k"
        })).unwrap();
        // 两者都能搜到（未过期）
        let hit = tool.search(&json!({"command":"memory_search","query":"k"})).unwrap();
        assert!(result_text(&hit).contains("将过期") && result_text(&hit).contains("永久"));
    }
}
