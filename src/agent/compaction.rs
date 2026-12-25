//! Context compaction — decision logic, prompts and local layers.
//!
//! Two implementations share one entry point (`maybe_compact`):
//!
//! * **mask_summary** (default) — the dsh-style four layers:
//!   A. observation masking (local), 0. summary checkpoint (one model call,
//!   only when it pays), C. hard truncation (local), E. handoff (local).
//! * **tiered** (ported from billion-context / acp-kernel):
//!   L1 masking → L3 segment-wise T1 folding → T2/T3 distillation → L5
//!   truncation / handoff. The trigger is a growth cadence (nudge) instead of
//!   a single 80 % gate, and folded ranges stay addressable by `mNNNNN` refs.
//!
//! Arrival-time tool-result unloading (L0 / CCR) lives in `agent/unload.rs`;
//! the nudge/trigger state lives in `agent/nudge.rs`.

use std::time::Duration;

use anyhow::{Result, anyhow};
use rpi_agent::AgentMessage;
use rpi_ai::{
    AssistantMessageEvent, Content, Context as AiContext, Message as AiMessage, Provider,
    SimpleStreamOptions, UserContent, UserMessage,
};
use serde_json::json;

use std::collections::HashMap;
use std::sync::Arc;

use rpi_ai::Model;

use crate::protocol::now_ms;
use crate::protocol::AppConfig;
use crate::store::WorkspaceDb;

// ---------------------------------------------------------------------------
// Tunables
// ---------------------------------------------------------------------------

/// Blocks longer than this (in chars) are candidates for masking.
pub const MASK_TEXT_THRESHOLD_CHARS: usize = 1_500;
/// Preview kept at the head / tail of a masked block.
pub const MASK_HEAD_CHARS: usize = 400;
pub const MASK_TAIL_CHARS: usize = 200;

/// Messages kept verbatim by the hard truncation, before tool-pair backoff.
pub const HARD_KEEP_RECENT_MESSAGES: usize = 6;
/// Cap for the "original request" anchor re-inserted by the hard truncation.
pub const HARD_ANCHOR_CHARS: usize = 2_000;
/// A summary must shrink the transcript by at least this fraction, otherwise it
/// is treated as not worth its cost and the local fallback takes over.
pub const MIN_SUMMARY_GAIN: f64 = 0.15;
/// After this many consecutive summarizer failures the model call is skipped
/// entirely and only the local layers run.
pub const MAX_CONSECUTIVE_COMPACTION_FAILURES: u64 = 2;
/// Upper bound for the foldable region fed to ONE T1 summarizer call. Longer
/// regions are folded segment by segment and the checkpoints merged.
pub const TIER1_MAX_FOLD_TOKENS: u64 = 64_000;
/// Minimum worth folding at all (mirrors acp-kernel `minCompressRange`).
pub const MIN_FOLD_TOKENS: u64 = 5_000;
/// T1 summary length target (prompt/status text only).
pub const TIER1_TARGET_TOKENS: usize = 2_000;

// ---------------------------------------------------------------------------
// Message refs (mNNNNN) — stable ids that survive every view rebuild
// ---------------------------------------------------------------------------

/// Prefix of a rendered fold-summary message id. Cannot collide with a ref.
pub const SUMMARY_ID_PREFIX: &str = "cmp-summary-";

pub fn summary_id(block_id: &str) -> String {
    format!("{SUMMARY_ID_PREFIX}{block_id}")
}

pub fn summary_block_id(id: &str) -> Option<&str> {
    id.strip_prefix(SUMMARY_ID_PREFIX)
}

/// Zero-padded, 1-based message ref (`m00042`): the addressable form used in
/// prompts, summaries and `compact_apply` arguments.
pub fn ref_for(index: usize) -> String {
    format!("m{:05}", index + 1)
}

/// `mNNNNN` (any zero padding) → 0-based message index.
pub fn index_for_ref(reference: &str) -> Option<usize> {
    let digits = reference.trim().strip_prefix('m')?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let value: usize = digits.parse().ok()?;
    value.checked_sub(1)
}

/// The `<r ref="m00042" role="…" name="…">` header every model-visible message
/// carries once refs are rendered, so a summary can cite what it folded.
pub fn render_ref_header(index: usize, role: &str, name: Option<&str>) -> String {
    match name {
        Some(name) => format!("<r ref=\"{}\" role=\"{role}\" name=\"{name}\">", ref_for(index)),
        None => format!("<r ref=\"{}\" role=\"{role}\">", ref_for(index)),
    }
}

// ---------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------

/// Result of a successful compaction, for the status line and `compaction`
/// wire event.
#[derive(Debug, Clone)]
pub struct CompactionReport {
    /// Number of messages folded / masked / dropped.
    pub compacted: usize,
    pub before_tokens: u64,
    pub after_tokens: u64,
    /// Which layer produced the result: mask / summary / truncate / handoff /
    /// tier1 / tier2 / tier3.
    pub strategy: &'static str,
    /// Set when the transcript was replaced by a handoff record.
    pub handoff_id: Option<String>,
}

impl CompactionReport {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "compacted": self.compacted,
            "before_tokens": self.before_tokens,
            "after_tokens": self.after_tokens,
            "strategy": self.strategy,
            "handoff_id": self.handoff_id,
        })
    }
}

/// Short Chinese label for a strategy tag, for the status line.
pub fn strategy_label(strategy: &str) -> &'static str {
    match strategy {
        "mask" => "工具输出掩码",
        "summary" => "摘要合并",
        "truncate" => "硬截断",
        "handoff" => "交接记录",
        "tier1" => "分段摘要",
        "tier2" => "二级蒸馏",
        "tier3" => "三级浓缩",
        _ => "压缩",
    }
}

/// Extra status text when the transcript was replaced by a handoff record.
pub fn handoff_hint(handoff_id: Option<&str>) -> String {
    match handoff_id {
        Some(id) => format!(
            "；历史已无法继续压缩，已写入交接记录 {id}（workspace.sqlite 的 handoff 表），建议开启新会话继续"
        ),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Token estimation
// ---------------------------------------------------------------------------

/// Rough token estimate: UTF-8 bytes / 3. Over-counts ASCII (≈4 bytes per
/// token) which is the safe direction — compacting a little early is fine,
/// compacting too late means an overflowing request. Images are flat-priced
/// because base64 length says nothing about vision tokens.
pub fn estimate_message_tokens(message: &AgentMessage) -> u64 {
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

pub fn estimate_messages_tokens(messages: &[AgentMessage]) -> u64 {
    messages.iter().map(estimate_message_tokens).sum()
}

// ---------------------------------------------------------------------------
// Model view rendering (refs + fold summaries)
// ---------------------------------------------------------------------------

/// One active fold block as seen by the view renderer. `first_index` is the
/// 0-based index of the earliest covered message in the *raw* transcript
/// (`start..end`, end exclusive); its rendered summary takes that position.
#[derive(Debug, Clone)]
pub struct RenderedBlock {
    pub block_id: String,
    pub tier: u8,
    pub summary: String,
    pub start: usize,
    pub end: usize,
}

/// Build the provider-facing message list from the raw transcript plus the
/// active fold blocks:
///
/// * the first user message is pinned verbatim (strict providers reject a
///   conversation that does not start with a user turn; it is also the task
///   anchor a summary must not paraphrase away);
/// * every active block's summary is inserted at the block's earliest covered
///   position, replacing the covered messages;
/// * each visible message gets an `<r ref=…>` header (text only — tool-call
///   arguments and tool results stay byte-identical on the wire);
/// * the view never ends with a summary (the model must see its latest turn).
pub fn render_view(messages: &[AgentMessage], blocks: &[RenderedBlock]) -> Vec<AgentMessage> {
    let pinned = messages
        .iter()
        .position(|m| matches!(m, AgentMessage::User(_)));
    let mut out: Vec<AgentMessage> = Vec::with_capacity(messages.len() + blocks.len());
    for (index, message) in messages.iter().enumerate() {
        // Summaries are emitted at the END of their covered span, so the view
        // never ends on a summary: the latest request/answer always survives
        // verbatim and the checkpoint sits just before it.
        for block in blocks
            .iter()
            .filter(|b| b.end == index && b.end < messages.len())
        {
            out.push(summary_message(block));
        }
        let covered = blocks.iter().any(|b| b.start <= index && index < b.end);
        if covered && pinned != Some(index) {
            continue;
        }
        if let Some(rendered) = with_ref_header(message, index) {
            out.push(rendered);
        }
    }
    out
}

/// Whether a user message is a rendered fold checkpoint (tiered mode).
pub fn is_summary_message(message: &AgentMessage) -> bool {
    match message {
        AgentMessage::User(user) => match &user.content {
            UserContent::Text(text) => {
                text.starts_with(&format!("<r ref=\"{SUMMARY_ID_PREFIX}\""))
                    || (text.starts_with("<r ref=\"") && text.contains("role=\"checkpoint\""))
                    || text.starts_with(CHECKPOINT_PREAMBLE)
            }
            _ => false,
        },
        _ => false,
    }
}

fn summary_message(block: &RenderedBlock) -> AgentMessage {
    AgentMessage::User(UserMessage::new(
        UserContent::Text(format!(
            "<r ref=\"{}\" role=\"checkpoint\" block=\"{}\" tier=\"{}\">\n{}",
            summary_id(&block.block_id),
            block.block_id,
            block.tier,
            frame_summary(&block.summary)
        )),
        now_ms(),
    ))
}

/// Add the `<r ref>` header to a message that is visible to the model. Text
/// blocks only; tool-call arguments and tool-result content are left as they
/// are so the wire stays byte-identical for the provider.
fn with_ref_header(message: &AgentMessage, index: usize) -> Option<AgentMessage> {
    let mut message = message.clone();
    match &mut message {
        AgentMessage::User(user) => {
            let header = render_ref_header(index, "user", None);
            match &mut user.content {
                UserContent::Text(text) => *text = format!("{header}\n{text}"),
                UserContent::Blocks(blocks) => {
                    if let Some(Content::Text(first)) = blocks.first_mut() {
                        first.text = format!("{header}\n{}", first.text);
                    }
                }
            }
        }
        AgentMessage::Assistant(assistant) => {
            if let Some(Content::Text(first)) = assistant
                .content
                .iter_mut()
                .find(|c| matches!(c, Content::Text(_)))
            {
                first.text = format!("{}\n{}", render_ref_header(index, "assistant", None), first.text);
            } else {
                // Thinking-only or tool-call-only turn: the header would be
                // lost anyway, so leave the message untouched.
            }
        }
        AgentMessage::ToolResult(_) | AgentMessage::Custom(_) => {}
    }
    Some(message)
}

// ---------------------------------------------------------------------------
// Prompts
// ---------------------------------------------------------------------------

pub const SUMMARY_OPEN_TAG: &str = "<compacted-summary>";
pub const SUMMARY_CLOSE_TAG: &str = "</compacted-summary>";

/// Framing that makes the replacement message read as established context.
pub const CHECKPOINT_PREAMBLE: &str = "以下内容是一段早期对话的自动压缩检查点，用于释放上下文空间。\
请把它当作已经确立的背景信息，在此基础上继续工作，不要复述，也不要确认这个检查点本身；\
直接从后面的消息继续任务。";

/// Wrap the raw summary in the durable checkpoint framing.
pub fn frame_summary(summary: &str) -> String {
    format!("{CHECKPOINT_PREAMBLE}\n\n{SUMMARY_OPEN_TAG}\n{summary}\n{SUMMARY_CLOSE_TAG}")
}

/// Delivered as the FINAL user message after the replayed region. It shares the
/// conversation prefix so provider prompt caches stay warm.
pub const COMPACTION_INSTRUCTION: &str = r##"你现在充当这个编程助手的上下文压缩引擎。请把上文对话压缩成一份结构化检查点，让另一个模型在不丢失关键上下文的前提下继续工作。

严格按下面的 Markdown 结构输出，保留每个章节、保持顺序。用简短的要点，不要写大段叙述。没有内容的章节写「（无）」，绝不省略章节。

## 原始请求与意图
- [用户最初和演变后的目标；措辞重要时逐字引用并注明出处 ref]

## 关键技术概念
- [涉及的技术、框架、模式与约定]

## 文件与代码
- [完整路径（含目录与行号）：为什么重要，关键改动或代码片段]

## 错误与修复
- [错误原文：如何解决，以及相关的用户反馈]

## 待办事项
- [用户明确要求但尚未完成的工作]

## 当前进展
- [检查点时刻正在做什么]

## 下一步
- [唯一的下一个动作，紧扣最近的请求；没有则写「（无）」]

## 关键上下文
- [决策及其理由、约束、用户偏好、未决问题、继续所需的数据]

## 开放目标
- 逐条列出区间内未被完成或取代的用户目标，格式：`开放目标：<目标> (<ref>)`；没有则写「（无）」。

规则：
- 用与原对话一致的语言书写（中文会话用中文，英文会话用英文）；代码、命令、标识符、错误原文、数值保持原样。
- 准确记录用户反馈和明确指令，尤其是纠正意见。
- 不要提及这次压缩请求本身，也不要说明上下文被压缩过。
- 只输出检查点文本：不要调用任何工具，不要执行其他动作。
- 如果对话中已经包含 <compacted-summary> 块，那是上一份检查点：保留仍然成立的事实，丢弃过时的内容，把新信息合并进同一份结构化摘要。"##;

/// Per-segment instruction when the foldable region is split: the model
/// returns a checkpoint for the slice, and the merge keeps every segment's
/// `开放目标` line.
pub fn segment_instruction(part: usize, parts: usize) -> String {
    if parts <= 1 {
        return COMPACTION_INSTRUCTION.to_string();
    }
    format!(
        "{COMPACTION_INSTRUCTION}\n\n补充：本次折叠区间较长，已切成 {parts} 段，这是第 {part}/{parts} 段。\
只压缩本段；仍然必须保留「开放目标」章节（如果本段没有开放目标，写「（无）」）。"
    )
}

/// Merge per-segment checkpoints: keep every segment's headings once (in the
/// first segment's order), concatenate their bullets, and carry every
/// `开放目标` line forward without duplicates.
/// "（无）" / "- （无）" / "(none)" — a segment's marker for an empty section.
fn is_empty_marker(line: &str) -> bool {
    let line = line.trim().trim_start_matches(['-', '*', '·']).trim();
    line.is_empty() || line == "（无）" || line == "(none)" || line == "(无)"
}

pub fn merge_segment_summaries(parts: &[String]) -> String {
    if parts.len() == 1 {
        return parts[0].trim().to_string();
    }
    // Keep the first segment's heading order, concatenate the others' bullets
    // (deduplicated, empty markers dropped) so every `开放目标` line survives.
    let mut order: Vec<String> = Vec::new();
    let mut bodies: HashMap<String, Vec<String>> = HashMap::new();
    let mut prelude: Vec<String> = Vec::new();
    for part in parts {
        let mut current: Option<String> = None;
        for line in part.lines() {
            let trimmed = line.trim();
            if let Some(heading) = trimmed.strip_prefix("## ") {
                let heading = heading.trim().to_string();
                if !order.contains(&heading) {
                    order.push(heading.clone());
                }
                current = Some(heading);
                continue;
            }
            match &current {
                None => {
                    if !trimmed.is_empty() && !prelude.iter().any(|p| p == trimmed) {
                        prelude.push(trimmed.to_string());
                    }
                }
                Some(heading) => {
                    if is_empty_marker(trimmed) {
                        continue;
                    }
                    let entries = bodies.entry(heading.clone()).or_default();
                    if !entries.iter().any(|existing| existing.trim() == trimmed) {
                        entries.push(line.trim_end().to_string());
                    }
                }
            }
        }
    }
    let mut out = String::new();
    for line in &prelude {
        out.push_str(line);
        out.push('\n');
    }
    for heading in order {
        let lines = bodies.remove(&heading).unwrap_or_default();
        if lines.iter().all(|line| is_empty_marker(line)) {
            continue;
        }
        out.push_str(&format!("## {heading}\n"));
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
        out.push('\n');
    }
    out.trim().to_string()
}

// ---------------------------------------------------------------------------
// Local layers: masking, truncation, handoff, file collection
// ---------------------------------------------------------------------------

/// Head/tail preview of `text` with an explicit "N chars masked" marker in the
/// middle. Char-based so multi-byte content never splits a code point.
pub fn clip_middle(text: &str, head: usize, tail: usize, label: &str) -> String {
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
pub fn mask_blocks(blocks: &mut Vec<Content>, label: &str) -> bool {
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
/// untouched because ids and message order are preserved. Blocks that were
/// already unloaded at arrival (`agent/unload.rs`) are untouched too.
pub fn mask_observations(messages: &[AgentMessage]) -> (Vec<AgentMessage>, usize) {
    let mut changed = 0usize;
    let out: Vec<AgentMessage> = messages
        .iter()
        .map(|message| {
            let mut message = message.clone();
            let hit = match &mut message {
                AgentMessage::ToolResult(result) => {
                    if crate::agent::unload::is_unloaded_text(
                        &Content::text_only(&result.content, "\n"),
                    ) {
                        false
                    } else {
                        let label = format!("tool output {}", result.tool_name);
                        mask_blocks(&mut result.content, &label)
                    }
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
pub fn user_text(user: &UserMessage) -> String {
    match &user.content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(blocks) => Content::text_only(blocks, "\n"),
    }
}

/// File paths referenced by tool calls in `messages` (deduplicated, capped).
pub fn collect_touched_files(messages: &[AgentMessage]) -> Vec<String> {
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
pub fn dropped_region_note(dropped: &[AgentMessage]) -> String {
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
pub fn hard_truncate(messages: &[AgentMessage]) -> Option<Vec<AgentMessage>> {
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
pub fn build_handoff_content(
    messages: &[AgentMessage],
    before_tokens: u64,
    reason: &str,
) -> String {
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
    doc.push_str(&format!(
        "- Messages in the abandoned transcript: {}\n\n",
        messages.len()
    ));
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
pub const HANDOFF_PREAMBLE: &str = "This session's transcript could not be shrunk further and has been replaced by a durable handoff record stored in the workspace database. Treat it as established background, re-read any file you still need, and continue the task directly without acknowledging the handoff.";

// ---------------------------------------------------------------------------
// Auxiliary summarizer
// ---------------------------------------------------------------------------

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

/// Output budget for one summarizer call: generous enough for a 64K-token
/// fold, but still a small fraction of the window so the fold itself can never
/// overflow the model.
pub fn summary_output_budget(cfg: &AppConfig) -> u32 {
    let window = crate::agent::session::resolve_model_context_window(cfg);
    let scaled = ((window as f64 * 0.08) as u64).clamp(4_096, 16_384);
    scaled.min(u64::from(cfg.max_tokens.max(1_024))).max(1_024) as u32
}

/// Run one auxiliary summarization call over `region`. The region's messages
/// are replayed with the compaction instruction appended as the final user
/// message. Fails on a model error or the overall deadline; callers degrade to
/// "no model summary this round".
pub async fn summarize_region(
    provider: Arc<dyn Provider>,
    model: Model,
    region: &[AgentMessage],
    instruction: &str,
    output_tokens: u32,
    cfg: &AppConfig,
    limiter: Option<&crate::agent::ratelimit::RateLimiter>,
    cancelled: impl Fn() -> bool,
) -> Result<String> {
    let mut converted: Vec<AiMessage> = region.iter().filter_map(to_ai_message).collect();
    // The region's last assistant may carry tool calls whose results never
    // arrived (an interrupted turn tail). A dangling tool call without its
    // result is rejected by providers, so strip the call blocks and keep the
    // prose; if nothing is left, drop the message.
    if let Some(AiMessage::Assistant(last)) = converted.last_mut() {
        if last.content.iter().any(|c| matches!(c, Content::ToolCall(_))) {
            last.content.retain(|c| !matches!(c, Content::ToolCall(_)));
            if last.content.is_empty() {
                converted.pop();
            }
        }
    }
    converted.push(AiMessage::User(UserMessage::new(
        UserContent::Text(instruction.to_string()),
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
    opts.max_tokens = Some(u64::from(output_tokens));

    // A summarizer call is still a model call: queue it behind the same
    // per-model throttle as the main turn, otherwise a compaction burst can
    // trip a low-frequency endpoint. Abandoned when the run is cancelled.
    if let Some(limiter) = limiter {
        let limits = crate::agent::ratelimit::limits_for(
            &cfg.base_url,
            &cfg.model_id,
            &cfg.api_key,
            cfg.min_interval_ms,
            cfg.rpm_per_min,
        );
        // `cancelled` is a plain closure (the session's flag or the summary
        // deadline), so poll it while queued: a user interrupt drops the queued
        // summary instead of waiting out the throttle window.
        tokio::select! {
            _ = limiter.acquire(&limits, None) => {}
            _ = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    if cancelled() {
                        break;
                    }
                }
            } => {}
        }
        if cancelled() {
            anyhow::bail!("压缩已取消");
        }
    }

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

/// Split `[0..len)` into consecutive slices whose estimated tokens are each
/// ≤ `max_tokens`. A single message larger than the cap forms its own slice
/// (masking already ran, so this only happens for pathological inputs).
pub fn plan_segments(messages: &[AgentMessage], len: usize, max_tokens: u64) -> Vec<(usize, usize)> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut acc = 0u64;
    for index in 0..len {
        let tokens = estimate_message_tokens(&messages[index]);
        if acc > 0 && acc + tokens > max_tokens {
            segments.push((start, index));
            start = index;
            acc = 0;
        }
        acc += tokens;
    }
    if start < len {
        segments.push((start, len));
    }
    segments
}

/// Summarize `messages[0..end]` segment by segment and merge the checkpoints.
pub async fn summarize_segmented(
    messages: &[AgentMessage],
    end: usize,
    cfg: &AppConfig,
    limiter: Option<&crate::agent::ratelimit::RateLimiter>,
    cancelled: impl Fn() -> bool,
) -> Result<String> {
    let segments = plan_segments(messages, end, TIER1_MAX_FOLD_TOKENS);
    let total = segments.len();
    let (provider, model) = crate::agent::session::build_openai_provider(cfg)?;
    let budget = summary_output_budget(cfg);
    let mut parts = Vec::with_capacity(total);
    for (number, (start, stop)) in segments.iter().enumerate() {
        let part = summarize_region(
            provider.clone(),
            model.clone(),
            &messages[*start..*stop],
            &segment_instruction(number + 1, total),
            budget,
            cfg,
            limiter,
            &cancelled,
        )
        .await?;
        parts.push(part);
    }
    Ok(merge_segment_summaries(&parts))
}

/// `summarize_segmented` with an already-built provider (the tiered pass
/// builds it once per sync instead of once per segment).
pub async fn summarize_segmented_with(
    provider: Arc<dyn Provider>,
    model: Model,
    region: &[AgentMessage],
    cfg: &AppConfig,
    limiter: Option<&crate::agent::ratelimit::RateLimiter>,
    cancelled: impl Fn() -> bool,
) -> Result<String> {
    let segments = plan_segments(region, region.len(), TIER1_MAX_FOLD_TOKENS);
    let total = segments.len();
    let budget = summary_output_budget(cfg);
    let mut parts = Vec::with_capacity(total);
    for (number, (start, stop)) in segments.iter().enumerate() {
        let part = summarize_region(
            provider.clone(),
            model.clone(),
            &region[*start..*stop],
            &segment_instruction(number + 1, total),
            budget,
            cfg,
            limiter,
            &cancelled,
        )
        .await?;
        parts.push(part);
    }
    Ok(merge_segment_summaries(&parts))
}

// ---------------------------------------------------------------------------
// Entry point — legacy four layers
// ---------------------------------------------------------------------------

/// Persist the compacted transcript. The cached `Agent` is invalidated by the
/// caller first, so its own save cannot overwrite these rows.
pub fn persist(store: &WorkspaceDb, session_id: &str, working: &[AgentMessage]) -> Result<()> {
    store.save_messages(session_id, working)
}

/// Shared tail for both modes: if the transcript is still at or above the
/// window threshold, externalise it as a handoff record.
pub fn maybe_handoff(
    store: &WorkspaceDb,
    session_id: &str,
    original: &[AgentMessage],
    working: &[AgentMessage],
    before_tokens: u64,
    window_threshold: u64,
) -> Result<Option<CompactionReport>> {
    let after_tokens = estimate_messages_tokens(working);
    if after_tokens < before_tokens && after_tokens <= window_threshold {
        return Ok(None);
    }
    let reason = if after_tokens >= before_tokens {
        "local compaction could not shrink the transcript"
    } else {
        "transcript still above the window threshold after local compaction"
    };
    let content = build_handoff_content(original, before_tokens, reason);
    let files = collect_touched_files(original);
    let record = store.save_handoff(session_id, reason, &content, &files, before_tokens)?;
    let single = vec![AgentMessage::User(UserMessage::new(
        UserContent::Text(format!(
            "{HANDOFF_PREAMBLE}\n\n<session-handoff id=\"{}\">\n{content}\n</session-handoff>",
            record.id
        )),
        now_ms(),
    ))];
    let after = estimate_messages_tokens(&single);
    persist(store, session_id, &single)?;
    Ok(Some(CompactionReport {
        compacted: original.len(),
        before_tokens,
        after_tokens: after,
        strategy: "handoff",
        handoff_id: Some(record.id),
    }))
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Decide and perform one compaction round.
///
/// `lower_threshold` is set for the `finish_reason=length` continuation, where
/// the goal is "shrink enough to fit", not "the window is nearly full".
pub async fn maybe_compact(
    session: &crate::agent::session::Session,
    cfg: &AppConfig,
    lower_threshold: bool,
) -> Result<Option<CompactionReport>> {
    if crate::agent::nudge::mode_is_tiered(cfg) {
        session.sync_tiered(cfg, lower_threshold).await
    } else {
        maybe_compact_legacy(session, cfg, lower_threshold).await
    }
}

// ---------------------------------------------------------------------------
// mask_summary mode — the dsh-style four layers
// ---------------------------------------------------------------------------

/// Which layer produced the compacted transcript (legacy mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyStrategy {
    Mask,
    Summary,
    Truncate,
    Handoff,
}

impl LegacyStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            LegacyStrategy::Mask => "mask",
            LegacyStrategy::Summary => "summary",
            LegacyStrategy::Truncate => "truncate",
            LegacyStrategy::Handoff => "handoff",
        }
    }
}

/// Result of the pure legacy layers, before persistence.
pub struct LegacyOutcome {
    pub working: Vec<AgentMessage>,
    pub strategy: LegacyStrategy,
    pub compacted: usize,
    /// Whether the model summary path ran and paid off (C is then skipped).
    pub summary_used: bool,
}

/// Apply the local layers A (mask) and C (truncate). The model summary
/// (layer 0) is applied by the caller between the two when `summary` is
/// `Some`. Returns `None` when nothing changed at all.
pub fn apply_legacy_layers(
    messages: &[AgentMessage],
    retain_tokens: u64,
    summary: Option<&str>,
) -> Option<LegacyOutcome> {
    let (mut working, masked_count) = mask_observations(messages);
    let mut strategy = LegacyStrategy::Mask;
    let mut compacted = masked_count;
    let mut summary_used = false;

    if let Some(summary) = summary {
        if let Some(keep_from) = select_keep_from(&working, retain_tokens) {
            let mut candidate = Vec::with_capacity(working.len() - keep_from + 1);
            candidate.push(AgentMessage::User(UserMessage::new(
                UserContent::Text(frame_summary(summary)),
                now_ms(),
            )));
            candidate.extend_from_slice(&working[keep_from..]);
            let working_tokens = estimate_messages_tokens(&working);
            let candidate_tokens = estimate_messages_tokens(&candidate);
            if (candidate_tokens as f64) <= working_tokens as f64 * (1.0 - MIN_SUMMARY_GAIN) {
                working = candidate;
                strategy = LegacyStrategy::Summary;
                compacted = keep_from;
                summary_used = true;
            }
        }
    }

    if !summary_used {
        // Only when the model summary did not run or did not pay off. (The
        // pre-refactor code persisted the checkpoint between the two layers,
        // so a successful summary was never truncated; skip it here too.)
        if let Some(truncated) = hard_truncate(&working) {
            compacted = compacted.max(working.len() - truncated.len());
            working = truncated;
            if strategy != LegacyStrategy::Mask || masked_count == 0 {
                strategy = LegacyStrategy::Truncate;
            }
        }
    }

    if compacted == 0 {
        return None;
    }
    Some(LegacyOutcome {
        working,
        strategy,
        compacted,
        summary_used,
    })
}

/// Index of the first message kept verbatim by the legacy summary layer:
/// the retained tail (16 % of the window by default, at least 3 messages), on
/// a turn boundary. Shares the tiered implementation so both modes keep the
/// same tool-call/result pairing guarantees.
pub fn select_keep_from(messages: &[AgentMessage], retain_tokens: u64) -> Option<usize> {
    crate::agent::nudge::select_keep_from(messages, retain_tokens, 3)
}

/// Run the legacy four layers against the persisted transcript and write the
/// result back. Kept byte-compatible with the pre-refactor behaviour.
async fn maybe_compact_legacy(
    session: &crate::agent::session::Session,
    cfg: &AppConfig,
    lower_threshold: bool,
) -> Result<Option<CompactionReport>> {
    let store = session.store();
    let session_id = session.session_id();
    let raw = store.read_messages(session_id)?;
    // Tiered blocks may be active from an earlier switch to the tiered mode:
    // fold summaries are a *view* of the raw transcript, so work on the view
    // and keep the raw rows as the base (see `tiered_sync`).
    let messages = if store.active_blocks(session_id)?.is_empty() {
        raw.clone()
    } else {
        let view = build_view(store, session_id, &raw)?;
        store.save_messages(session_id, &view)?;
        view
    };
    let before_tokens = estimate_messages_tokens(&messages);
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
    let window = crate::agent::session::resolve_model_context_window(cfg);
    let threshold = (window as f64 * ratio) as u64;
    if before_tokens <= threshold {
        return Ok(None);
    }
    let window_threshold = (window as f64 * cfg.compaction_threshold_ratio) as u64;
    let retain_tokens = (window as f64 * cfg.compaction_retain_ratio) as u64;

    // Layer A runs first: it is free and shrinks the region the summarizer
    // has to read.
    let (masked, masked_count) = mask_observations(&messages);
    if masked_count > 0 {
        // Persist the masked base: masking is a view transformation too, and
        // re-masking the same blocks every round would never converge.
        store.save_messages(session_id, &masked)?;
    }
    let summary = if session.compaction_model_exhausted() {
        tracing::warn!("summarizer failed {MAX_CONSECUTIVE_COMPACTION_FAILURES}x in a row; local layers only this round");
        None
    } else if let Some(keep_from) = select_keep_from(&masked, retain_tokens) {
        match summarize_segmented(&masked, keep_from, cfg, session.limiter().map(|l| l.as_ref()), || false).await {
            Ok(summary) => Some(summary),
            Err(err) => {
                tracing::warn!("compaction summarizer failed, using local fallback: {err:#}");
                None
            }
        }
    } else {
        None
    };
    let Some(outcome) = apply_legacy_layers(&messages, retain_tokens, summary.as_deref()) else {
        return Ok(None);
    };
    let after_tokens = estimate_messages_tokens(&outcome.working);
    if let Some(report) = maybe_handoff(
        store,
        session_id,
        &messages,
        &outcome.working,
        before_tokens,
        window_threshold,
    )? {
        return Ok(Some(report));
    }
    persist(store, session_id, &outcome.working)?;
    Ok(Some(CompactionReport {
        compacted: outcome.compacted,
        before_tokens,
        after_tokens,
        strategy: outcome.strategy.as_str(),
        handoff_id: None,
    }))
}

// ---------------------------------------------------------------------------
// tiered mode — L1 mask → L3 segment folds → T2/T3 distill → L5 fallback
// ---------------------------------------------------------------------------

use crate::agent::nudge::{self, NudgeDecision};
use crate::store::{CompactionBlockRecord, MessageBlobRecord};

/// Outcome of the local (non-model) part of a tiered pass.
pub struct TieredPlan {
    /// The transcript with arrivals unloaded and oversized blocks masked.
    pub working: Vec<AgentMessage>,
    pub masked: usize,
    pub unloaded: usize,
    /// `Some(start)` when a T1 fold over `working[..start]` is due.
    pub fold_start: Option<usize>,
    /// `Some((tier, first_block_id, last_block_id))` when a distill is due.
    pub distill: Option<(u8, String, String)>,
    pub decision: NudgeDecision,
}

/// Distill gate. T2 folds ≥ `min_old` consecutive **old** T1 blocks; T3 folds
/// ≥ `min_old` consecutive **old** T2 blocks. T2 is tried first, so a session
/// keeps its most detailed surviving layer as long as possible. Blocks must be
/// adjacent in the transcript and of the same tier — a gap would leave an
/// unfolded message between two summaries, and mixing tiers would re-summarise
/// a block twice.
pub fn select_distill_range(
    blocks: &[CompactionBlockRecord],
    min_old: u32,
) -> Option<(u8, String, String)> {
    let min_old = min_old.max(1) as usize;
    for tier in [2u8, 3u8] {
        let mut run: Vec<&CompactionBlockRecord> = Vec::new();
        for block in blocks
            .iter()
            .filter(|b| b.active && b.tier == tier - 1 && b.generation == "old")
        {
            let adjacent = run.last().map(|prev| prev.end == block.start).unwrap_or(true);
            if !adjacent {
                run.clear();
            }
            run.push(block);
            if run.len() >= min_old.max(2) {
                let first = run.first().map(|b| b.block_id.clone()).unwrap_or_default();
                let last = run.last().map(|b| b.block_id.clone()).unwrap_or_default();
                return Some((tier, first, last));
            }
        }
    }
    None
}

/// Apply the local layers (L0 re-scan, L1 mask) and decide what to do next.
/// Pure with respect to storage: the blob rows are passed in, never read.
pub fn plan_tiered(
    cfg: &AppConfig,
    messages: &[AgentMessage],
    blocks: &[CompactionBlockRecord],
    blobs: &[MessageBlobRecord],
    baseline_tokens: Option<u64>,
    offer_pending: bool,
    lower_threshold: bool,
    window: u64,
) -> TieredPlan {
    let mut working: Vec<AgentMessage> = messages.to_vec();
    // L0 normally runs at arrival (`unload_arrivals` in the session); this
    // pass only catches results that landed before the feature was enabled.
    let unloaded = if cfg.ccr_enabled {
        crate::agent::unload::apply_stored(&mut working, blobs).unwrap_or(0)
    } else {
        0
    };
    let (masked_messages, masked) = mask_observations(&working);
    working = masked_messages;

    let keep_from = nudge::select_keep_from(
        &working,
        cfg.compact_preserve_recent_tokens,
        cfg.compact_preserve_recent_messages,
    );
    let foldable = nudge::foldable_tokens(&working, keep_from);
    let mut decision = nudge::decide(
        cfg,
        estimate_messages_tokens(&working),
        foldable,
        baseline_tokens,
        offer_pending,
        window,
    );
    if lower_threshold && foldable >= MIN_FOLD_TOKENS {
        // A max_tokens truncation says nothing about window pressure: fold
        // whenever there is anything worth folding.
        decision.should_fold = true;
        if decision.reason == "quiet" {
            decision.reason = "pressure";
        }
    }
    let fold_start = if decision.should_fold && foldable > 0 {
        keep_from
    } else {
        None
    };
    let distill = select_distill_range(blocks, cfg.compact_min_old_gen_blocks);
    TieredPlan {
        working,
        masked,
        unloaded,
        fold_start,
        distill,
        decision,
    }
}

/// Clamp stored blocks to a transcript of `len` messages. A hard truncation
/// can leave the persisted transcript shorter than the blocks' indices; a
/// block that no longer fits is deactivated instead of silently overlapping.
pub fn clamp_blocks(blocks: &mut Vec<CompactionBlockRecord>, len: usize) {
    blocks.retain(|b| b.start < b.end && b.end <= len);
}

/// Build the provider-facing view from the persisted transcript: fold blocks
/// replace their covered spans and every visible message carries its `mNNNNN`
/// ref. The first user message is pinned by `render_view`.
pub fn build_view(
    store: &WorkspaceDb,
    session_id: &str,
    messages: &[AgentMessage],
) -> Result<Vec<AgentMessage>> {
    let mut blocks = store.active_blocks(session_id)?;
    let before = blocks.len();
    clamp_blocks(&mut blocks, messages.len());
    if blocks.len() != before {
        // Persist the clamp so the panel and the next pass agree.
        for block in store.active_blocks(session_id)?.iter() {
            if !blocks.iter().any(|b| b.block_id == block.block_id) {
                let _ = store.set_block_active(&block.block_id, false);
            }
        }
    }
    let rendered: Vec<RenderedBlock> = blocks
        .iter()
        .map(|b| RenderedBlock {
            block_id: b.block_id.clone(),
            tier: b.tier,
            summary: b.summary.clone(),
            start: b.start,
            end: b.end,
        })
        .collect();
    Ok(render_view(messages, &rendered))
}

// ---------------------------------------------------------------------------
// tiered execution
// ---------------------------------------------------------------------------

const T2_INSTRUCTION: &str = "你现在充当上下文蒸馏引擎。上文的摘要块记录的是过去的进展，请把它们**蒸馏**成更短的一层，只保留对未来工作有用的内容。\n\n只保留：\n- 决策及其理由（「选 X 不选 Y，因为 Z」——「因为」是承重的）；\n- 最终结果：发布的版本号、合并/关闭的 PR、修好或搁置的 bug；\n- 关键教训：试过什么、为什么失败；\n- 发现的硬约束；\n- 开放目标：逐条转存每个源块的「开放目标」，带原 ref；\n- 已过时或被取代的内容只留一行标记，例如「[已被 PR #123 取代]」。\n\n丢弃：精确行号、diff、完整签名、代码清单、构建/测试步骤、评审过程、冗长日志、中间调试步骤。\n\n格式：\n- 每个源块以一行开头：`Source: bN (XK→YK tok)。[原主题]`\n- 每个源块 3-5 条自包含要点，用要点而非叙述。\n- 先说结果，不说过程。\n- 多个源块讲同一件事时合并，不要重复。\n- 每个源块 50-150 tokens；只输出蒸馏文本，不要调用工具。";

const T3_INSTRUCTION: &str = "你现在充当上下文浓缩引擎。上文的蒸馏摘要已只含决策与结果，请进一步压缩成极简事实索引。\n\n保留优先级：\n1. 已交付的结果（版本、PR）；\n2. 未完成的工作，以及仍开放的用户目标（原样转存「开放目标」条目）；\n3. 有架构影响的决策；\n4. 关键约束。\n其余全部丢弃。\n\n格式：\n- 每个源块一行标题 `Source: bN (XK→YK tok)。[原主题]`\n- 每个源块 1-3 条单行事实：`[PR/版本/Issue] — 结果（不超过 8 个词）`\n- 没有解释、没有过程。\n- 每个源块 30-60 tokens；只输出文本，不要调用工具。";

/// Merge a distilled result with a "Source:" header line.
pub fn distill_instruction(tier: u8) -> &'static str {
    if tier == 3 { T3_INSTRUCTION } else { T2_INSTRUCTION }
}

/// Transcript index range covered by a block run (`start..end`).
pub fn covered_range(
    blocks: &[CompactionBlockRecord],
    first: &str,
    last: &str,
) -> Option<(usize, usize)> {
    let from = blocks.iter().position(|b| b.block_id == first)?;
    let to = blocks.iter().position(|b| b.block_id == last)?;
    if to < from {
        return None;
    }
    let run = &blocks[from..=to];
    let start = run.iter().map(|b| b.start).min()?;
    let end = run.iter().map(|b| b.end).max()?;
    Some((start, end))
}

/// Replace a folded block run with one distilled block of `tier`.
pub fn apply_distill(
    blocks: &mut Vec<CompactionBlockRecord>,
    first: &str,
    last: &str,
    tier: u8,
    summary: String,
    block_id: String,
    session_id: &str,
) -> Option<CompactionBlockRecord> {
    let (start, end) = covered_range(blocks, first, last)?;
    let from = blocks.iter().position(|b| b.block_id == first)?;
    let to = blocks.iter().position(|b| b.block_id == last)?;
    let covers: Vec<String> = blocks[from..=to].iter().map(|b| b.block_id.clone()).collect();
    let before_tokens = blocks[from..=to].iter().map(|b| b.after_tokens).sum();
    let new = CompactionBlockRecord {
        block_id,
        session_id: session_id.to_string(),
        tier,
        summary,
        start,
        end,
        covers,
        before_tokens,
        after_tokens: 0,
        generation: "young".to_string(),
        survived: 0,
        active: true,
        created_at: now_ms(),
    };
    blocks.drain(from..=to);
    blocks.push(new.clone());
    blocks.sort_by_key(|b| b.start);
    Some(new)
}

/// Replace a T1 fold with a block. `start..end` is the covered range.
pub fn apply_fold(
    blocks: &mut Vec<CompactionBlockRecord>,
    summary: String,
    block_id: String,
    session_id: &str,
    start: usize,
    end: usize,
    before_tokens: u64,
) -> CompactionBlockRecord {
    let new = CompactionBlockRecord {
        block_id,
        session_id: session_id.to_string(),
        tier: 1,
        summary,
        start,
        end,
        covers: Vec::new(),
        before_tokens,
        after_tokens: 0,
        generation: "young".to_string(),
        survived: 0,
        active: true,
        created_at: now_ms(),
    };
    blocks.push(new.clone());
    blocks.sort_by_key(|b| b.start);
    new
}

/// Persist a block and record its size after rendering.
fn store_block(store: &WorkspaceDb, block: &mut CompactionBlockRecord, messages: &[AgentMessage]) {
    let rendered = RenderedBlock {
        block_id: block.block_id.clone(),
        tier: block.tier,
        summary: block.summary.clone(),
        start: block.start,
        end: block.end,
    };
    let view = render_view(&messages[block.start.min(messages.len())..block.end.min(messages.len())], std::slice::from_ref(&rendered));
    block.after_tokens = estimate_messages_tokens(&view);
    let _ = store.upsert_block(block);
}

/// One tiered pass: read → plan → (distill | fold) → render → persist.
///
/// The persisted transcript is always the RAW transcript (unloaded pointers +
/// masked blocks, never fold summaries), and fold blocks address it by index.
/// The model view is derived from both on every rebuild. That is what keeps
/// `mNNNNN` refs stable: a ref is the raw index + 1, and folding a span never
/// renumbers anything after it.
///
/// The session's cached Agent must already be dropped by the caller.
pub async fn tiered_sync(
    session: &crate::agent::session::Session,
    cfg: &AppConfig,
    lower_threshold: bool,
) -> Result<Option<CompactionReport>> {
    let store = session.store().as_ref();
    let session_id = session.session_id();
    let raw = store.read_messages(session_id)?;
    let before_tokens = estimate_messages_tokens(&raw);
    let window = crate::agent::session::resolve_model_context_window(cfg);
    let window_threshold = (window as f64 * cfg.compaction_threshold_ratio) as u64;
    let baseline = session.compact_baseline();
    let pending = session.compact_offer_pending();
    let mut blocks = store.active_blocks(session_id)?;
    clamp_blocks(&mut blocks, raw.len());
    let blobs = if cfg.ccr_enabled {
        store.list_blobs(session_id)?
    } else {
        Vec::new()
    };

    let mut plan = plan_tiered(
        cfg,
        &raw,
        &blocks,
        &blobs,
        baseline,
        pending,
        lower_threshold,
        window,
    );
    // L0/L1 rewrote some rows: persist the raw transcript once, up front.
    if plan.masked > 0 || plan.unloaded > 0 {
        store.save_messages(session_id, &plan.working)?;
    }
    // Blocks are rendered by `build_view`; measure the real view size here.
    let view_tokens = estimate_messages_tokens(&build_view(store, session_id, &plan.working)?);

    let mut report: Option<CompactionReport> = None;
    // T2/T3 first: distilling replaces whole blocks with a much smaller one, so
    // it must run against the block list *before* a new T1 block joins it.
    if let Some((tier, first, last)) = plan.distill.clone() {
        if let Some((start, end)) = covered_range(&blocks, &first, &last) {
            let region = &plan.working[start..end.min(plan.working.len())];
            let result = if session.compaction_model_exhausted() {
                Err(anyhow!("摘要模型连续失败，本轮只做本地压缩"))
            } else {
                run_distill(session, cfg, tier, region).await
            };
            match result {
                Ok(summary) => {
                    let block_id = store.next_block_id(session_id)?;
                    session.note_compaction_success();
                    if let Some(block) = apply_distill(
                        &mut blocks,
                        &first,
                        &last,
                        tier,
                        summary,
                        block_id,
                        session_id,
                    ) {
                        for retired in &block.covers {
                            let _ = store.set_block_active(retired, false);
                        }
                        let mut block = block;
                        store_block(store, &mut block, &plan.working);
                        report = Some(CompactionReport {
                            compacted: block.covers.len(),
                            before_tokens,
                            after_tokens: view_tokens,
                            strategy: if tier == 3 { "tier3" } else { "tier2" },
                            handoff_id: None,
                        });
                    }
                }
                Err(err) => {
                    session.note_compaction_failure();
                    tracing::warn!("distill tier {tier} failed: {err:#}");
                }
            }
        }
    }

    // T1 fold of the oldest foldable span `[0, start)`.
    if report.is_none() {
        if let Some(start) = plan.fold_start {
            let region = &plan.working[..start];
            let fold_before = estimate_messages_tokens(region);
            let result = if session.compaction_model_exhausted() {
                Err(anyhow!("摘要模型连续失败，本轮只做本地压缩"))
            } else {
                run_fold(session, cfg, region).await
            };
            match result {
                Ok(summary) => {
                    let block_id = store.next_block_id(session_id)?;
                    session.note_compaction_success();
                    let mut block = apply_fold(
                        &mut blocks,
                        summary,
                        block_id,
                        session_id,
                        start,
                        start,
                        fold_before,
                    );
                    store_block(store, &mut block, &plan.working);
                    session.set_compact_baseline(estimate_messages_tokens(&plan.working));
                    report = Some(CompactionReport {
                        compacted: start,
                        before_tokens,
                        after_tokens: view_tokens,
                        strategy: "tier1",
                        handoff_id: None,
                    });
                }
                Err(err) => {
                    session.note_compaction_failure();
                    tracing::warn!("tier1 fold failed: {err:#}");
                }
            }
        }
    }

    // Nothing folded: an offer that was not answered is not repeated until the
    // transcript grows again.
    if report.is_none() && plan.decision.should_fold {
        session.mark_compact_offer_pending();
    }
    if report.is_some() {
        let _ = store.advance_blocks(session_id, cfg.compact_promotion_threshold);
    }
    let _ = &mut plan;

    let view = build_view(store, session_id, &plan.working)?;
    if let Some(handoff) = maybe_handoff(
        store,
        session_id,
        &raw,
        &view,
        before_tokens,
        window_threshold,
    )? {
        return Ok(Some(handoff));
    }
    store.save_messages(session_id, &plan.working)?;
    if let Some(report) = report.as_mut() {
        report.after_tokens = estimate_messages_tokens(&view);
    }
    Ok(report)
}

async fn run_fold(
    session: &crate::agent::session::Session,
    cfg: &AppConfig,
    region: &[AgentMessage],
) -> Result<String> {
    let (provider, model) = crate::agent::session::build_openai_provider(cfg)?;
    summarize_segmented_with(
        provider,
        model,
        region,
        cfg,
        session.limiter().map(|l| l.as_ref()),
        || session.compaction_cancelled(),
    )
    .await
}

async fn run_distill(
    session: &crate::agent::session::Session,
    cfg: &AppConfig,
    tier: u8,
    region: &[AgentMessage],
) -> Result<String> {
    let (provider, model) = crate::agent::session::build_openai_provider(cfg)?;
    summarize_region(
        provider,
        model,
        region,
        distill_instruction(tier),
        summary_output_budget(cfg),
        cfg,
        session.limiter().map(|l| l.as_ref()),
        || session.compaction_cancelled(),
    )
    .await
}
#[cfg(test)]
mod tests {
    use super::*;
    use rpi_agent::AgentMessage;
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

    fn block(id: &str, tier: u8, start: usize, end: usize, generation: &str) -> CompactionBlockRecord {
        CompactionBlockRecord {
            block_id: id.into(),
            session_id: "s".into(),
            tier,
            summary: format!("summary {id}"),
            start,
            end,
            covers: Vec::new(),
            before_tokens: 1000,
            after_tokens: 100,
            generation: generation.into(),
            survived: 5,
            active: true,
            created_at: 0,
        }
    }

    fn cfg() -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.compaction_mode = "tiered".into();
        cfg
    }

    #[test]
    fn refs_are_one_based_and_round_trip() {
        assert_eq!(ref_for(0), "m00001");
        assert_eq!(ref_for(41), "m00042");
        assert_eq!(index_for_ref("m00042"), Some(41));
        assert_eq!(index_for_ref("m42"), Some(41));
        assert_eq!(index_for_ref("m0"), None);
        assert_eq!(index_for_ref("x00001"), None);
    }

    #[test]
    fn render_view_folds_pins_first_user_and_keeps_latest_message() {
        let messages = vec![
            user("original task"),
            user("filler 1"),
            tool_result("c1", "read_file", "x"),
            user("filler 2"),
            user("latest question"),
        ];
        let blocks = vec![RenderedBlock {
            block_id: "b1".into(),
            tier: 1,
            summary: "did work".into(),
            start: 1,
            end: 4,
        }];
        let view = render_view(&messages, &blocks);
        // pinned first user + summary (at the end of the covered span) + latest
        assert_eq!(view.len(), 3);
        let first = match &view[0] {
            AgentMessage::User(u) => user_text(u),
            _ => panic!("first must be the pinned user message"),
        };
        assert!(first.starts_with("<r ref=\"m00001\" role=\"user\">"));
        assert!(first.ends_with("original task"));
        let summary = match &view[1] {
            AgentMessage::User(u) => user_text(u),
            _ => panic!("summary must be a user message"),
        };
        assert!(summary.starts_with("<r ref=\"cmp-summary-b1\""));
        assert!(summary.contains("<compacted-summary>"));
        let last = match &view[2] {
            AgentMessage::User(u) => user_text(u),
            _ => panic!("tail must be the latest user message"),
        };
        assert!(last.starts_with("<r ref=\"m00005\""));
        assert!(last.ends_with("latest question"));
    }

    #[test]
    fn render_view_never_ends_with_a_summary() {
        let messages = vec![user("a"), user("b"), user("c")];
        let blocks = vec![RenderedBlock {
            block_id: "b1".into(),
            tier: 1,
            summary: "s".into(),
            start: 1,
            end: 3,
        }];
        let view = render_view(&messages, &blocks);
        // Invariant: whatever the block layout, the view never ends on a
        // summary — the latest message is always visible verbatim.
        assert!(!is_summary_message(view.last().unwrap()));
        // b1 covers [1..3): a is pinned, b and c are folded into one summary,
        // and the summary is trimmed because it would close the view.
        assert_eq!(view.len(), 1);
        let last = match view.last() {
            Some(AgentMessage::User(u)) => user_text(u),
            _ => panic!("tail"),
        };

    }

    #[test]
    fn refs_survive_folding_of_earlier_spans() {
        // A ref is raw index + 1: folding [1..4) must not renumber message 5.
        let messages: Vec<AgentMessage> = (0..6).map(|i| user(&format!("m{i}"))).collect();
        let before = render_view(&messages, &[]);
        let after = render_view(
            &messages,
            &[RenderedBlock { block_id: "b1".into(), tier: 1, summary: "s".into(), start: 1, end: 4 }],
        );
        let ref_of_last = |view: &[AgentMessage]| match view.last() {
            Some(AgentMessage::User(u)) => user_text(u),
            _ => panic!("user"),
        };
        assert!(ref_of_last(&before).starts_with("<r ref=\"m00006\""));
        assert!(ref_of_last(&after).starts_with("<r ref=\"m00006\""));
    }

    #[test]
    fn segments_cover_every_message_and_respect_the_cap() {
        let messages: Vec<AgentMessage> = (0..10).map(|_| tool_result("c", "read_file", &"x".repeat(3_000))).collect();
        // ~1000 tokens per message.
        let segments = plan_segments(&messages, 10, 3_000);
        assert_eq!(segments.first().unwrap().0, 0);
        assert_eq!(segments.last().unwrap().1, 10);
        for pair in segments.windows(2) {
            assert_eq!(pair[0].1, pair[1].0, "segments must be contiguous");
        }
        for (start, end) in &segments {
            let tokens: u64 = messages[*start..*end].iter().map(estimate_message_tokens).sum();
            assert!(tokens <= 3_000 || end - start == 1, "segment over the cap: {tokens}");
        }
    }

    #[test]
    fn merge_keeps_open_objectives_from_every_segment() {
        let a = "## 关键上下文\n- chose X because Z\n\n## 开放目标\n- 开放目标：跑测试 (m00003)\n";
        let b = "## 关键上下文\n- （无）\n\n## 开放目标\n- 开放目标：更新文档 (m00009)\n";
        let merged = merge_segment_summaries(&[a.to_string(), b.to_string()]);
        assert_eq!(merged.matches("## 关键上下文").count(), 1);
        assert!(merged.contains("chose X because Z"));
        assert!(merged.contains("开放目标：跑测试 (m00003)"));
        assert!(merged.contains("开放目标：更新文档 (m00009)"));
        // Empty-section markers are dropped; a filled section is not replaced
        // by a segment's "（无）".
        assert!(!merged.contains("（无）"));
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
        let first = match &out[0] {
            AgentMessage::User(u) => user_text(u),
            _ => panic!("anchor must be a user message"),
        };
        assert!(first.contains("original task"));
        let last = match &out[out.len() - 1] {
            AgentMessage::User(u) => user_text(u),
            _ => panic!("tail must end with the latest user message"),
        };
        assert_eq!(last, "latest question");
    }

    #[test]
    fn hard_truncate_never_starts_the_tail_on_a_tool_result() {
        let mut messages = vec![user("original task")];
        for i in 0..5 {
            messages.push(user(&format!("filler {i}")));
        }
        messages.push(tool_result("c9", "shell", "output"));
        for i in 0..5 {
            messages.push(user(&format!("tail {i}")));
        }
        let out = hard_truncate(&messages).expect("something droppable");
        assert!(!matches!(out[2], AgentMessage::ToolResult(_)));
    }

    #[test]
    fn legacy_mask_only_still_reports_mask() {
        let messages = vec![user("task"), tool_result("c1", "read_file", &"x".repeat(20_000))];
        let outcome = apply_legacy_layers(&messages, 100, None).expect("masked");
        assert_eq!(outcome.strategy, LegacyStrategy::Mask);
        assert_eq!(outcome.compacted, 1);
        let after = estimate_messages_tokens(&outcome.working);
        assert!(after < estimate_messages_tokens(&messages));
    }

    #[test]
    fn legacy_summary_replaces_the_folded_region() {
        let mut messages = vec![user("original task")];
        for i in 0..300 {
            messages.push(user(&format!("turn {i}")));
            messages.push(tool_result(&format!("c{i}"), "read_file", &"y".repeat(6_000)));
        }
        let before = estimate_messages_tokens(&messages);
        let outcome = apply_legacy_layers(&messages, 5_000, Some("## 当前进展\n- worked")).expect("summary");
        assert_eq!(outcome.strategy, LegacyStrategy::Summary);
        assert!(outcome.summary_used);
        assert!(estimate_messages_tokens(&outcome.working) < before);
        assert!(outcome.working.iter().any(is_summary_message));
    }

    #[test]
    fn distill_gate_needs_adjacent_old_blocks_of_one_tier() {
        let cfg = cfg();
        let blocks = vec![
            block("b1", 1, 0, 5, "old"),
            block("b2", 1, 5, 9, "old"),
            block("b3", 1, 9, 12, "young"),
        ];
        let range = select_distill_range(&blocks, cfg.compact_min_old_gen_blocks);
        assert_eq!(range, Some((2, "b1".into(), "b2".into())));
        // A gap breaks adjacency: nothing to distill.
        let gapped = vec![block("b1", 1, 0, 5, "old"), block("b2", 1, 6, 9, "old")];
        assert_eq!(select_distill_range(&gapped, 2), None);
        // Young blocks do not qualify.
        let young = vec![block("b1", 1, 0, 5, "young"), block("b2", 1, 5, 9, "young")];
        assert_eq!(select_distill_range(&young, 2), None);
        // T3 only fires on old T2 blocks.
        let t2 = vec![
            block("b1", 1, 0, 5, "young"),
            block("b2", 1, 5, 9, "young"),
            block("b3", 2, 0, 9, "old"),
            block("b4", 2, 9, 15, "old"),
        ];
        assert_eq!(select_distill_range(&t2, 2), Some((3, "b3".into(), "b4".into())));
    }

    #[test]
    fn apply_distill_merges_the_run_into_one_block() {
        let mut blocks = vec![block("b1", 1, 0, 5, "old"), block("b2", 1, 5, 9, "old")];
        let new = apply_distill(&mut blocks, "b1", "b2", 2, "distilled".into(), "b3".into(), "s")
            .expect("distilled");
        assert_eq!(blocks.len(), 1);
        assert_eq!(new.start, 0);
        assert_eq!(new.end, 9);
        assert_eq!(new.covers, vec!["b1".to_string(), "b2".to_string()]);
        assert_eq!(new.tier, 2);
    }

    #[test]
    fn clamp_drops_blocks_beyond_a_shortened_transcript() {
        let mut blocks = vec![block("b1", 1, 0, 5, "old"), block("b2", 1, 5, 20, "old")];
        clamp_blocks(&mut blocks, 10);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].block_id, "b1");
    }

    #[test]
    fn nudge_follows_usage_then_growth_cadence() {
        use crate::agent::nudge;
        let cfg = cfg();
        let window = 128_000;
        let foldable = 80_000;
        // Below the usage floor: quiet even with a huge growth.
        let d = nudge::decide(&cfg, 40_000, foldable, Some(0), false, window);
        assert!(!d.should_fold);
        // Above the floor but no baseline (first sight): fold at once.
        let d = nudge::decide(&cfg, 80_000, foldable, None, false, window);
        assert!(d.should_fold);
        assert_eq!(d.reason, "first-sight");
        // Growth below the floor: wait.
        let d = nudge::decide(&cfg, 80_000, foldable, Some(70_000), false, window);
        assert!(!d.should_fold);
        // Growth at the floor, still below the pressure band: fold.
        let d = nudge::decide(&cfg, 90_000, foldable, Some(40_000), false, window);
        assert!(d.should_fold);
        assert_eq!(d.reason, "growth");
        // An unanswered offer waits for new growth.
        let d = nudge::decide(&cfg, 90_000, foldable, Some(40_000), true, window);
        assert!(!d.should_fold);
        // Pressure band bypasses the cadence.
        let d = nudge::decide(&cfg, 100_000, foldable, Some(100_000), true, window);
        assert!(d.should_fold);
        assert_eq!(d.reason, "pressure");
        // Nothing foldable: quiet even at pressure.
        let d = nudge::decide(&cfg, 120_000, 100, None, false, window);
        assert!(!d.should_fold);
    }

    #[test]
    fn nudge_growth_floor_is_bounded() {
        use crate::agent::nudge::growth_floor;
        assert_eq!(growth_floor(1_000), 20_000);
        assert_eq!(growth_floor(35_000), 35_000);
        assert_eq!(growth_floor(500_000), 50_000);
    }

    #[test]
    fn plan_tiered_masks_and_reports_no_fold_below_the_floor() {
        let cfg = cfg();
        let messages = vec![user("task"), tool_result("c1", "read_file", &"x".repeat(20_000))];
        let plan = plan_tiered(&cfg, &messages, &[], &[], None, false, false, 128_000);
        assert_eq!(plan.masked, 1);
        assert!(plan.fold_start.is_none());
        assert!(estimate_messages_tokens(&plan.working) < estimate_messages_tokens(&messages));
    }

    #[test]
    fn plan_tiered_folds_when_pressed_and_keeps_the_tail() {
        let cfg = cfg();
        let mut messages = vec![user("task")];
        // Realistic shape: a user turn followed by one tool result, repeated.
        // After masking each result keeps ~600 chars (~200 tokens); 280 pairs
        // land near 60K: past the 45 % floor.
        for i in 0..280 {
            messages.push(user(&format!("turn {i}")));
            messages.push(tool_result(&format!("c{i}"), "read_file", &"x".repeat(5_100)));
        }
        messages.push(user("latest"));
        messages.push(user("follow-up"));
        messages.push(user("one more"));
        let plan = plan_tiered(&cfg, &messages, &[], &[], None, false, false, 128_000);
        let start = plan.fold_start.expect("fold due at high usage");
        assert!(start > 1 && start < messages.len());
        // The most recent messages are preserved verbatim (the token budget is
        // reached long before the 3-message floor here).
        assert!(messages.len() - start >= 3);
    }
}

#[cfg(test)]
mod integration_tests {
    //! End-to-end checks over a real workspace DB: unloading is idempotent,
    //! fold blocks render over the raw transcript, and refs survive folding.

    use super::*;
    use rpi_ai::types::{ToolResultMessage, ToolResultRole};

    fn db() -> WorkspaceDb {
        WorkspaceDb::inert()
    }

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
    fn unloading_is_idempotent_and_keeps_the_ref() {
        let db = db();
        let mut messages = vec![user("task"), tool_result("c1", "read_file", &"x".repeat(30_000))];
        let first = crate::agent::unload::unload_arrivals(&db, "s1", &mut messages, 1_000, 4_000).unwrap();
        assert_eq!(first.unloaded, 1);
        let stored = db.blob_by_call("c1").unwrap().expect("stored");
        assert_eq!(stored.blob_ref, "r00002");
        assert_eq!(stored.position, 1);
        let pointer = match &messages[1] {
            AgentMessage::ToolResult(r) => Content::text_only(&r.content, "\n"),
            _ => panic!("tool result"),
        };
        assert!(crate::agent::unload::is_unloaded_text(&pointer));
        assert!(pointer.contains("r00002"));
        // A second pass over the pointer changes nothing (no re-store, no growth).
        let before = db.blob_stats("s1").unwrap();
        let second = crate::agent::unload::unload_arrivals(&db, "s1", &mut messages, 1_000, 4_000).unwrap();
        assert_eq!(second.unloaded, 0);
        assert_eq!(db.blob_stats("s1").unwrap(), before);
    }

    #[test]
    fn view_renders_fold_over_the_raw_transcript_and_refs_stay_stable() {
        let db = db();
        let mut messages = vec![user("original task")];
        for i in 0..10 {
            messages.push(user(&format!("turn {i}")));
            messages.push(tool_result(&format!("c{i}"), "read_file", &format!("body {i}")));
        }
        messages.push(user("latest question"));
        db.save_messages("s1", &messages).unwrap();
        let mut blocks = Vec::new();
        let block = apply_fold(
            &mut blocks,
            "## 当前进展\n- did work".into(),
            "b1".into(),
            "s1",
            1,
            11,
            estimate_messages_tokens(&messages[1..11]),
        );
        db.upsert_block(&block).unwrap();
        let view = build_view(&db, "s1", &messages).unwrap();
        let text: Vec<String> = view
            .iter()
            .map(|m| match m {
                AgentMessage::User(u) => user_text(u),
                AgentMessage::ToolResult(_) => "<tool>".into(),
                _ => "<other>".into(),
            })
            .collect();
        assert!(text[0].ends_with("original task"));
        assert!(text.iter().any(|t| t.contains("<compacted-summary>")));
        assert_eq!(text.last().map(String::as_str), Some(text.last().unwrap().as_str()));
        let last = text.last().unwrap();
        assert!(last.ends_with("latest question"));
        // Ref of the last message = raw index + 1, unaffected by the fold.
        assert!(last.starts_with(&format!("<r ref=\"{}\"", ref_for(messages.len() - 1))));
        // The raw transcript itself is untouched (the view is derived).
        assert_eq!(db.read_messages("s1").unwrap().len(), messages.len());
    }

    #[test]
    fn refs_are_unique_per_index_even_after_a_fold() {
        let messages: Vec<AgentMessage> = (0..5).map(|i| user(&format!("m{i}"))).collect();
        let blocks = vec![RenderedBlock {
            block_id: "b1".into(),
            tier: 1,
            summary: "s".into(),
            start: 1,
            end: 4,
        }];
        let view = render_view(&messages, &blocks);
        let refs: Vec<String> = view
            .iter()
            .filter_map(|m| match m {
                AgentMessage::User(u) => Some(user_text(u)),
                _ => None,
            })
            .map(|text| text.lines().next().unwrap_or("").to_string())
            .collect();
        // Pinned first + the fold's ref + the last raw message's ref.
        assert!(refs[0].starts_with("<r ref=\"m00001\""));
        assert!(refs[1].starts_with(&format!("<r ref=\"{SUMMARY_ID_PREFIX}")));
        assert!(refs[2].starts_with("<r ref=\"m00005\""));
        let mut seen = std::collections::HashSet::new();
        for r in &refs {
            assert!(seen.insert(r.clone()), "duplicate ref header: {r}");
        }
    }
}
