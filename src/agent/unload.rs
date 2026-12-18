//! L0 — arrival-time tool-result unloading (ported from billion-context's CCR).
//!
//! A tool result at or above `ccr_min_tool_tokens` is stored once, when it
//! arrives, and the transcript keeps a deterministic pointer:
//!
//! ```text
//! [unloaded bash · ~12.4K tok · ref r00042]
//! kind: shell output
//! cmd: cargo test -p rcode
//! head: running 42 tests ...
//! Retrieve the original with context_retrieve(ref="r00042"); payloads ≥ 4000
//! tokens come back as a file pointer you page through with read_file.
//! ```
//!
//! Why at arrival rather than at compaction time: the bytes never change again
//! afterwards, so the provider's prefix cache stays warm (a later masking pass
//! would rewrite them). Replacing the same `tool_call_id` twice is a no-op —
//! the first pointer wins.
//!
//! Refs (`rNNNNN`) are assigned in arrival order, i.e. transcript index + 1.
//! Unloaded results never move, so a ref keeps pointing at the same message
//! even after the tail is folded.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use rpi_ai::{Content, Tool};
use rpi_ai::types::Schema;
use rpi_agent::AgentMessage;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::protocol::now_ms;
use crate::store::{MessageBlobRecord, WorkspaceDb};

pub const RETRIEVE_TOOL_NAME: &str = "context_retrieve";
/// Payloads at or above this size are exported to a file instead of being
/// inlined into a retrieve response.
pub const BLOB_FILE_THRESHOLD_TOKENS: u64 = 64_000;
/// Head preview length kept in the pointer.
pub const POINTER_HEAD_CHARS: usize = 160;

fn format_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        tokens.to_string()
    } else if tokens < 10_000 {
        format!("{:.1}K", tokens as f64 / 1_000.0)
    } else {
        format!("{}K", tokens / 1_000)
    }
}

/// `r00042` (1-based, zero padded), the pointer's addressable ref.
pub fn ref_for(index: usize) -> String {
    format!("r{:05}", index + 1)
}

/// `rNNNNN` → 0-based transcript index.
pub fn index_for_ref(reference: &str) -> Option<usize> {
    let digits = reference.trim().strip_prefix('r')?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<usize>().ok()?.checked_sub(1)
}

pub fn is_unloaded_text(text: &str) -> bool {
    text.trim_start().starts_with("[unloaded ")
}

/// Coarse content kind, so the pointer alone tells the model whether the
/// original is worth retrieving.
pub fn kind_of(tool_name: &str) -> &'static str {
    match tool_name {
        "read" | "read_file" | "view" => "file read",
        "grep" | "search" | "find" => "search output",
        "ls" | "list" => "directory listing",
        "bash" | "powershell" | "cmd" | "shell" | "exec" => "shell output",
        "write" | "edit" => "write/edit result",
        _ => "tool output",
    }
}

/// A short "what this was" line taken from the tool arguments: the command for
/// shells, the path for reads/writes, the pattern for searches.
pub fn args_summary(tool_name: &str, args: &Value) -> String {
    let field = match tool_name {
        "bash" | "powershell" | "cmd" | "shell" | "exec" => "command",
        "grep" | "search" => "pattern",
        _ => "path",
    };
    args.get(field)
        .or_else(|| args.get("file_path"))
        .or_else(|| args.get("query"))
        .and_then(Value::as_str)
        .map(|value| value.lines().next().unwrap_or("").trim().chars().take(200).collect())
        .unwrap_or_default()
}

/// The pointer text that replaces an unloaded tool result.
pub fn pointer_text(blob_ref: &str, tool_name: &str, tokens: u64, args_summary: &str, body: &str) -> String {
    let kind = kind_of(tool_name);
    let head: String = body
        .chars()
        .take(POINTER_HEAD_CHARS)
        .collect::<String>()
        .replace('\n', " ⏎ ");
    let mut out = format!(
        "[unloaded {tool_name} · ~{} tok · ref {blob_ref}]\nkind: {kind}\n",
        format_tokens(tokens)
    );
    if !args_summary.is_empty() {
        out.push_str(&format!("args: {args_summary}\n"));
    }
    out.push_str(&format!("head: {head}…\n"));
    out.push_str(&format!(
        "Retrieve the original with {RETRIEVE_TOOL_NAME}(ref=\"{blob_ref}\"); payloads ≥ {BLOB_FILE_THRESHOLD_TOKENS} tokens come back as a file pointer for read_file."
    ));
    out
}

/// Outcome of one arrival-time pass.
#[derive(Debug, Default)]
pub struct UnloadOutcome {
    pub unloaded: usize,
    pub tokens_saved: u64,
    pub before_tokens: u64,
    pub after_tokens: u64,
}

/// Store and replace every tool result that is (a) at or above `min_tokens`,
/// (b) not already a pointer, and (c) not stored yet. Runs at arrival time and
/// is therefore idempotent: a second call over the same transcript changes
/// nothing (the pointer is below the threshold and is recognised as such).
pub fn unload_arrivals(
    store: &WorkspaceDb,
    session_id: &str,
    messages: &mut [AgentMessage],
    min_tokens: u64,
    inline_tokens: u64,
) -> Result<UnloadOutcome, String> {
    let mut outcome = UnloadOutcome {
        before_tokens: crate::agent::compaction::estimate_messages_tokens(messages),
        ..Default::default()
    };
    // Collect first (the args lookup scans the whole transcript), then rewrite,
    // so the mutable borrow is never alive while `messages` is read.
    let mut candidates: Vec<(usize, String, String, u64, Value)> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let AgentMessage::ToolResult(result) = message else {
            continue;
        };
        let body = Content::text_only(&result.content, "\n");
        if body.trim().is_empty() || is_unloaded_text(&body) {
            continue;
        }
        let tokens = (body.len() as u64 / 3).max(1);
        if tokens < min_tokens {
            continue;
        }
        if let Ok(Some(_)) = store.blob_by_call(&result.tool_call_id) {
            continue;
        }
        let args = args_for_call(messages, &result.tool_call_id);
        candidates.push((index, result.tool_call_id.clone(), result.tool_name.clone(), tokens, args));
    }
    let _ = inline_tokens;
    for (index, tool_call_id, tool_name, tokens, args) in candidates {
        let AgentMessage::ToolResult(result) = &mut messages[index] else {
            continue;
        };
        let body = Content::text_only(&result.content, "\n");
        let blob_ref = ref_for(index);
        let mut record = MessageBlobRecord {
            blob_ref: blob_ref.clone(),
            session_id: session_id.to_string(),
            tool_call_id,
            tool_name: tool_name.clone(),
            kind: kind_of(&tool_name).to_string(),
            tokens,
            body: Some(body.clone()),
            file_path: None,
            position: index,
            created_at: now_ms(),
        };
        if tokens >= BLOB_FILE_THRESHOLD_TOKENS {
            record = export_blob(store, session_id, &record)?;
        }
        store
            .save_blob(&record)
            .map_err(|e| format!("保存卸载原文失败：{e:#}"))?;
        let pointer = pointer_text(&blob_ref, &tool_name, tokens, &args_summary(&tool_name, &args), &body);
        let pointer_tokens = (pointer.len() as u64 / 3).max(1);
        result.content = vec![Content::text(pointer)];
        outcome.unloaded += 1;
        outcome.tokens_saved += tokens.saturating_sub(pointer_tokens);
    }
    outcome.after_tokens = crate::agent::compaction::estimate_messages_tokens(messages);
    Ok(outcome)
}

/// Re-apply already-stored pointers to a transcript that still carries the
/// originals (a result that landed before unloading was enabled, or a restored
/// transcript). Never stores anything: only rows passed in are used, so a
/// caller that has no access to the store can still plan on the real view.
/// Returns the number of results replaced.
pub fn apply_stored(messages: &mut [AgentMessage], blobs: &[MessageBlobRecord]) -> Result<usize, String> {
    if blobs.is_empty() {
        return Ok(0);
    }
    let mut replaced = 0usize;
    for message in messages.iter_mut() {
        let AgentMessage::ToolResult(result) = message else {
            continue;
        };
        let body = Content::text_only(&result.content, "\n");
        if body.trim().is_empty() || is_unloaded_text(&body) {
            continue;
        }
        let Some(blob) = blobs.iter().find(|b| b.tool_call_id == result.tool_call_id) else {
            continue;
        };
        result.content = vec![Content::text(pointer_text(
            &blob.blob_ref,
            &result.tool_name,
            blob.tokens,
            "",
            &body,
        ))];
        replaced += 1;
    }
    Ok(replaced)
}

/// Tool arguments of the assistant tool call that produced `tool_call_id`.
fn args_for_call(messages: &[AgentMessage], tool_call_id: &str) -> Value {
    for message in messages.iter().rev() {
        let AgentMessage::Assistant(assistant) = message else {
            continue;
        };
        for block in &assistant.content {
            if let Content::ToolCall(call) = block {
                if call.id == tool_call_id {
                    return call.arguments.clone();
                }
            }
        }
    }
    Value::Null
}

/// Write a very large payload next to the workspace DB and keep only its path
/// in the row, so the database never balloons.
pub fn export_blob(
    store: &WorkspaceDb,
    session_id: &str,
    record: &MessageBlobRecord,
) -> Result<MessageBlobRecord, String> {
    let dir = blob_dir(store, session_id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建卸载目录失败：{e}"))?;
    let path = dir.join(format!("{}.txt", record.blob_ref));
    std::fs::write(&path, record.body.as_deref().unwrap_or(""))
        .map_err(|e| format!("写入卸载原文失败：{e}"))?;
    let mut record = record.clone();
    record.file_path = Some(path.to_string_lossy().to_string());
    record.body = None;
    Ok(record)
}

fn blob_dir(store: &WorkspaceDb, session_id: &str) -> PathBuf {
    store
        .data_root()
        .join("blobs")
        .join(safe_name(session_id))
}

fn safe_name(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// Keep the most recent `keep` sessions' payload files; older sessions'
/// pointers stay in the DB (the pointer text tells the model the original is
/// gone), so the disk never grows without bound.
pub fn prune_blobs(store: &WorkspaceDb, keep: usize) {
    let root = store.data_root().join("blobs");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let modified = e.metadata().ok()?.modified().ok()?;
            Some((modified, e.path()))
        })
        .collect();
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in dirs.into_iter().skip(keep) {
        let _ = std::fs::remove_dir_all(path);
    }
}

// ---------------------------------------------------------------------------
// context_retrieve tool
// ---------------------------------------------------------------------------

pub struct RetrieveTool {
    schema: Tool,
    store: Arc<WorkspaceDb>,
    session_id: String,
    inline_tokens: u64,
}

impl RetrieveTool {
    pub fn new(store: &Arc<WorkspaceDb>, session_id: String, inline_tokens: u64) -> Self {
        Self {
            schema: Tool {
                name: RETRIEVE_TOOL_NAME.into(),
                description: "Retrieve the original content behind an `[unloaded …]` tool-result \
                              pointer. Pass the pointer's ref (e.g. \"r00042\"). Small payloads are \
                              returned inline; large ones come back as a file path to page through \
                              with read_file. Use it only when you actually need the details — the \
                              pointer's kind/args/head is usually enough."
                    .into(),
                parameters: Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "ref": {
                            "type": "string",
                            "description": "Pointer ref from an `[unloaded …]` tool result, e.g. r00042"
                        },
                        "offset": {
                            "type": "integer",
                            "description": "Optional: 1-based line to start an inline response from (for paging through large payloads)."
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Optional: maximum number of lines to return (default 400)."
                        }
                    },
                    "required": ["ref"]
                })),
                constrained_sampling: None,
            },
            store: store.clone(),
            session_id,
            inline_tokens,
        }
    }
}

#[async_trait]
impl AgentTool for RetrieveTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        RETRIEVE_TOOL_NAME
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let Some(reference) = params.get("ref").and_then(Value::as_str) else {
            return Ok(AgentToolResult::text("context_retrieve 需要 ref 参数，例如 r00042。"));
        };
        if index_for_ref(reference).is_none() {
            return Ok(AgentToolResult::text(format!(
                "找不到 ref「{reference}」：ref 形如 r00042（来自 [unloaded …] 指针），请确认后重试。"
            )));
        }
        let blob = match self.store.blob_by_ref(&self.session_id, reference.trim()) {
            Ok(Some(blob)) => blob,
            Ok(None) => {
                return Ok(AgentToolResult::text(format!(
                    "ref {reference} 没有对应的原文（可能已被清理）。请重新运行工具获取内容。"
                )));
            }
            Err(err) => {
                return Ok(AgentToolResult::text(format!(
                    "读取原文失败：{err:#}；请重新运行工具。"
                )));
            }
        };
        let header = format!(
            "[original of {ref} · {} · ~{} tok]\n",
            blob.tool_name,
            format_tokens(blob.tokens),
            ref = blob.blob_ref
        );
        let Some(body) = blob.body else {
            let path = blob.file_path.unwrap_or_default();
            return Ok(AgentToolResult::text(format!(
                "{header}原文较大（~{} tok），已导出到文件：\n{path}\n用 read_file 分页读取需要的部分。",
                format_tokens(blob.tokens)
            )));
        };
        if blob.tokens <= self.inline_tokens {
            return Ok(AgentToolResult::text(format!("{header}{body}")));
        }
        // Medium payloads: page through lines rather than re-inflating the
        // whole thing (the pointer exists precisely to keep the window small).
        let offset = params
            .get("offset")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1) as usize;
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(400)
            .clamp(1, 2_000) as usize;
        let lines: Vec<&str> = body.lines().collect();
        let total = lines.len();
        let start = (offset - 1).min(total);
        let end = (start + limit).min(total);
        Ok(AgentToolResult::text(format!(
            "{header}第 {}-{} 行 / 共 {total} 行（~{} tok）。继续用 offset/limit 翻页。\n{}",
            start + 1,
            end,
            format_tokens(blob.tokens),
            lines[start..end].join("\n")
        )))
    }
}

/// Files that exist on disk for this session's large payloads (test helper).
pub fn exported_file(store: &WorkspaceDb, session_id: &str, blob_ref: &str) -> Option<PathBuf> {
    let path = blob_dir(store, session_id).join(format!("{blob_ref}.txt"));
    path.exists().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_roundtrip() {
        assert_eq!(ref_for(0), "r00001");
        assert_eq!(ref_for(41), "r00042");
        assert_eq!(index_for_ref("r00042"), Some(41));
        assert_eq!(index_for_ref(" r1 "), Some(0));
        assert_eq!(index_for_ref("r"), None);
        assert_eq!(index_for_ref("r0"), None);
        assert_eq!(index_for_ref("m00001"), None);
        assert_eq!(index_for_ref("rabc"), None);
    }

    #[test]
    fn pointer_is_recognised_and_keeps_the_ref() {
        let text = pointer_text("r00007", "bash", 12_400, "cargo test -p rcode", "running 42 tests\n…");
        assert!(is_unloaded_text(&text));
        assert!(text.contains("r00007"));
        assert!(text.contains("12K"));
        assert!(text.contains("shell output"));
        assert!(text.contains("cargo test -p rcode"));
        assert!(!text.contains("running 42 tests\n…"));
    }

    #[test]
    fn kinds_and_arg_summaries() {
        assert_eq!(kind_of("read_file"), "file read");
        assert_eq!(kind_of("bash"), "shell output");
        assert_eq!(kind_of("grep"), "search output");
        assert_eq!(kind_of("mystery"), "tool output");
        let args = json!({ "command": "cargo build\nsecond line" });
        assert_eq!(args_summary("bash", &args), "cargo build");
        let args = json!({ "pattern": "TODO" });
        assert_eq!(args_summary("grep", &args), "TODO");
    }
}
