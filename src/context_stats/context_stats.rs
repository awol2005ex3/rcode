//! Context statistics for one session — the dsh-context plugin port.
//!
//! Two data sources are combined:
//! * the persisted `messages` transcript (the agent's real context window),
//!   which carries each assistant message's provider-reported `Usage`
//!   (input / output / cache read / cache write / reasoning / total tokens);
//! * the append-only `events` log, which holds `status` payloads emitted when
//!   automatic compaction fires (before → after token counts).
//!
//! Token figures are real when the provider reports usage and estimated
//! (UTF-8 bytes / 3, the same heuristic the compaction trigger uses) for
//! messages that carry no usage — mainly user and tool-result rows.

use std::sync::Arc;

use rpi_agent::AgentMessage;
use rpi_ai::Content;
use serde_json::{json, Value};

use crate::events::EventBus;
use crate::protocol::{now_ms, AppConfig};
use crate::session::MODEL_CONTEXT_WINDOW;
use crate::store::WorkspaceDb;

/// Aggregated statistics for a single session's context window.
#[derive(Default)]
pub struct ContextStats {
    pub message_count: u64,
    pub user_messages: u64,
    pub assistant_messages: u64,
    pub tool_results: u64,
    pub tool_calls: u64,
    pub checkpoints: u64,
    /// Provider-reported totals summed across assistant turns.
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub total_tokens: i64,
    /// Number of assistant turns that actually reported usage.
    pub usage_reports: u64,
    /// Estimated tokens of the messages that carry no usage, so the estimated
    /// window total stays consistent.
    pub estimated_other_tokens: u64,
    /// Current estimated window size (real usage + estimated remainder).
    pub estimated_context_tokens: u64,
    pub compactions: u64,
    pub last_compaction: Option<Value>,
    pub tokens_before_last_compaction: Option<u64>,
}

/// Tokens for one message, returning both the estimate and — for assistant
/// turns — the provider-reported usage if present.
fn message_tokens(message: &AgentMessage) -> (u64, Option<&rpi_ai::Usage>) {
    match message {
        AgentMessage::User(user) => {
            let text_len = match &user.content {
                rpi_ai::UserContent::Text(text) => text.len(),
                rpi_ai::UserContent::Blocks(blocks) => Content::text_only(blocks, "\n").len(),
            };
            ((text_len as u64 / 3).max(1), None)
        }
        AgentMessage::Assistant(a) => {
            let estimated: u64 = a
                .content
                .iter()
                .map(|c| match c {
                    Content::Text(t) => t.text.len(),
                    Content::Thinking(t) => t.thinking.len(),
                    Content::ToolCall(call) => call.arguments.to_string().len(),
                    Content::Image(_) => 4_096,
                })
                .sum::<usize>() as u64
                / 3;
            let usage = if a.usage.total_tokens > 0 {
                Some(&a.usage)
            } else {
                None
            };
            (estimated.max(1), usage)
        }
        AgentMessage::ToolResult(result) => {
            let text_len = Content::text_only(&result.content, "\n").len();
            ((text_len as u64 / 3).max(1), None)
        }
        AgentMessage::Custom(custom) => {
            let text_len = Content::text_only(&custom.content, "\n").len();
            ((text_len as u64 / 3).max(1), None)
        }
    }
}

/// Count tool calls in an assistant message's content blocks.
fn count_tool_calls(message: &AgentMessage) -> u64 {
    match message {
        AgentMessage::Assistant(a) => a
            .content
            .iter()
            .filter(|c| matches!(c, Content::ToolCall(_)))
            .count() as u64,
        _ => 0,
    }
}

fn is_checkpoint(message: &AgentMessage) -> bool {
    match message {
        AgentMessage::User(user) => match &user.content {
            rpi_ai::UserContent::Text(text) => text.contains("<compacted-summary>"),
            rpi_ai::UserContent::Blocks(blocks) => {
                Content::text_only(blocks, "\n").contains("<compacted-summary>")
            }
        },
        _ => false,
    }
}

pub fn compute(
    store: &Arc<WorkspaceDb>,
    bus: &EventBus,
    cfg: &AppConfig,
) -> Result<Value, anyhow::Error> {
    let session_id = bus.session_id();
    let messages = store.read_messages(&session_id)?;

    let mut stats = ContextStats::default();
    // Per-usage-bearing-turn series for the trend chart, in chronological order.
    let mut trend: Vec<Value> = Vec::new();
    // Token contribution grouped by source: system(assistant text+thinking) /
    // tool results / user prompts — approximated by message kind + estimates,
    // so the donut always has something to show even before real usage lands.
    let mut comp_user: u64 = 0;
    let mut comp_assistant_text: u64 = 0;
    let mut comp_reasoning: u64 = 0;
    let mut comp_tool_results: u64 = 0;
    // Tokens attributable to each tool's result, for the per-tool breakdown.
    let mut tool_tokens: std::collections::HashMap<String, u64> = std::collections::HashMap::new();

    for message in &messages {
        stats.message_count += 1;
        let (estimated, usage) = message_tokens(message);
        stats.tool_calls += count_tool_calls(message);
        match message {
            AgentMessage::User(_) => {
                stats.user_messages += 1;
                stats.estimated_other_tokens += estimated;
                comp_user += estimated;
                if is_checkpoint(message) {
                    stats.checkpoints += 1;
                }
            }
            AgentMessage::Assistant(a) => {
                stats.assistant_messages += 1;
                // Split the estimated cost by content kind so the composition
                // donut reflects where the assistant's own output went.
                let mut thinking_est = 0u64;
                let mut text_est = 0u64;
                for c in &a.content {
                    match c {
                        Content::Thinking(t) => thinking_est += t.thinking.len() as u64 / 3,
                        Content::Text(t) => text_est += t.text.len() as u64 / 3,
                        Content::ToolCall(call) => {
                            let _ = call;
                        }
                        Content::Image(_) => {}
                    }
                }
                comp_reasoning += thinking_est;
                comp_assistant_text += text_est.max(1);
                if let Some(usage) = usage {
                    stats.usage_reports += 1;
                    stats.input_tokens += usage.input;
                    stats.output_tokens += usage.output;
                    stats.cache_read_tokens += usage.cache_read;
                    stats.cache_write_tokens += usage.cache_write;
                    stats.reasoning_tokens += usage.reasoning.unwrap_or(0);
                    stats.total_tokens += usage.total_tokens;
                    trend.push(json!({
                        "ts": a.timestamp,
                        "input": usage.input,
                        "output": usage.output,
                        "cache_read": usage.cache_read,
                        "cache_write": usage.cache_write,
                        "reasoning": usage.reasoning.unwrap_or(0),
                        "total": usage.total_tokens,
                    }));
                } else {
                    stats.estimated_other_tokens += estimated;
                }
            }
            AgentMessage::ToolResult(result) => {
                stats.tool_results += 1;
                stats.estimated_other_tokens += estimated;
                comp_tool_results += estimated;
                *tool_tokens.entry(result.tool_name.clone()).or_insert(0) += estimated;
            }
            AgentMessage::Custom(_) => {
                stats.estimated_other_tokens += estimated;
            }
        }
    }

    // Per-tool ranking (descending), capped to the top 8 by the frontend.
    let mut tool_rank: Vec<Value> = tool_tokens.into_iter().map(|(name, tokens)| {
        json!({ "name": name, "tokens": tokens })
    }).collect();
    tool_rank.sort_by(|a, b| {
        let av = a.get("tokens").and_then(Value::as_u64).unwrap_or(0);
        let bv = b.get("tokens").and_then(Value::as_u64).unwrap_or(0);
        bv.cmp(&av)
    });

    // Compaction history: the `compaction` events emitted alongside the status
    // line. Structured fields are read directly, no text parsing needed.
    let mut compactions: Vec<Value> = Vec::new();
    for event in bus.history_since(0) {
        if event.kind != "compaction" {
            continue;
        }
        let payload = &event.payload;
        compactions.push(json!({
            "ts": event.ts,
            "seq": event.seq,
            "before_tokens": payload.get("before_tokens").cloned().unwrap_or(Value::Null),
            "after_tokens": payload.get("after_tokens").cloned().unwrap_or(Value::Null),
            "compacted": payload.get("compacted").cloned().unwrap_or(Value::Null),
        }));
    }
    stats.compactions = compactions.len() as u64;
    stats.last_compaction = compactions.last().cloned();
    stats.tokens_before_last_compaction = compactions
        .last()
        .and_then(|value| value.get("before_tokens").and_then(Value::as_u64));

    // Current window pressure: real usage + estimated remainder.
    stats.estimated_context_tokens = stats.total_tokens.max(0) as u64 + stats.estimated_other_tokens;
    let window = MODEL_CONTEXT_WINDOW;
    let threshold_tokens = (window as f64 * cfg.compaction_threshold_ratio) as u64;
    let retain_tokens = (window as f64 * cfg.compaction_retain_ratio) as u64;
    let usage_pct = (stats.estimated_context_tokens as f64 / window as f64 * 100.0).min(100.0);

    Ok(json!({
        "window": window,
        "threshold_tokens": threshold_tokens,
        "retain_tokens": retain_tokens,
        "compaction_enabled": cfg.compaction_enabled,
        "estimated_context_tokens": stats.estimated_context_tokens,
        "usage_pct": (usage_pct * 10.0).round() / 10.0,
        "usage_reports": stats.usage_reports,
        "provider_tokens": {
            "input": stats.input_tokens,
            "output": stats.output_tokens,
            "cache_read": stats.cache_read_tokens,
            "cache_write": stats.cache_write_tokens,
            "reasoning": stats.reasoning_tokens,
            "total": stats.total_tokens,
        },
        "message_breakdown": {
            "user": stats.user_messages,
            "assistant": stats.assistant_messages,
            "tool_results": stats.tool_results,
            "tool_calls": stats.tool_calls,
            "checkpoints": stats.checkpoints,
        },
        "message_count": stats.message_count,
        // Chronological usage series (one point per assistant turn that reported
        // usage) — drives the per-request trend chart.
        "trend": trend,
        // Approximate token composition by source, for the donut chart.
        "composition": {
            "user": comp_user,
            "assistant": comp_assistant_text,
            "reasoning": comp_reasoning,
            "tool_results": comp_tool_results,
        },
        // Tool-result token ranking (descending).
        "tool_rank": tool_rank,
        "compactions": compactions,
        "compaction_count": stats.compactions,
        "last_compaction": stats.last_compaction,
        "updated_at": now_ms(),
    }))
}
