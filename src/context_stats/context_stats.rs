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

/// Flatten a `tool_end` result payload (serialized `AgentToolResult`) into the
/// plain text the model saw — image blocks carry no text and are skipped.
fn tool_result_text(result: Option<&Value>) -> String {
    let Some(result) = result else {
        return String::new();
    };
    result
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Did this tool call fail? `is_error` covers tool errors and non-zero shell
/// exits; the two soft refusals below return `Ok` text so the model can adapt
/// (approval denied, path outside the workspace) — they still read as failures
/// to a human looking at the panel.
fn tool_failed(is_error: bool, text: &str) -> bool {
    is_error || text.contains("未执行：") || text.contains("路径被拒绝")
}

/// Bucket a failed call into a short reason the panel can rank. Tool text is
/// free-form, so this is a keyword heuristic; the raw first line rides along
/// as the sample so nothing is lost when the bucket is wrong.
fn classify_tool_failure(text: &str) -> &'static str {
    let lower = text.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    if lower.contains("未执行：") {
        "审批未通过 / 已中断"
    } else if lower.contains("路径被拒绝") {
        "路径越界被拒绝"
    } else if has(&["permission denied", "access is denied", "eacces", "os error 5", "sandbox", "沙箱"]) {
        "权限或沙箱限制"
    } else if has(&["timed out", "timeout", "超时"]) {
        "执行超时"
    } else if has(&["exited with code", "exit code", "exit status"]) {
        "命令非零退出"
    } else if has(&["no such file", "not found", "cannot find", "不存在", "找不到", "未找到"]) {
        "文件或路径不存在"
    } else if has(&[
        "expectedoccurrences",
        "no match",
        "not matched",
        "ambiguous",
        "不唯一",
        "未匹配",
        "参数",
        "invalid",
    ]) {
        "参数 / 文本匹配失败"
    } else if has(&["aborted", "cancelled", "canceled", "中断", "已取消"]) {
        "已取消 / 已中断"
    } else {
        "其他错误"
    }
}

/// First non-empty line of a failure message, collapsed and clipped — short
/// enough for a tooltip, and stable when the panel re-renders.
fn failure_sample(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(120).collect()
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
    let raw = store.read_messages(&session_id)?;
    let tiered = crate::agent::nudge::mode_is_tiered(cfg);
    // Tiered mode: the persisted rows are the RAW transcript and the fold blocks
    // are a view over it — measure what the model actually receives.
    let messages = if tiered {
        crate::agent::compaction::build_view(store, &session_id, &raw).unwrap_or_else(|_| raw.clone())
    } else {
        raw.clone()
    };
    let raw_tokens: u64 = raw.iter().map(crate::agent::compaction::estimate_message_tokens).sum();
    let (blob_count, blob_tokens) = store.blob_stats(&session_id).unwrap_or((0, 0));
    let block_counts = store.block_tier_counts(&session_id).unwrap_or([0; 4]);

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
    // Fixed per-build overhead, read from the latest `context_fixed` snapshot:
    // the composed system prompt (bytes) and the serialized tool definitions
    // (each `Tool` → JSON, bytes). Both are bytes / 3, the same heuristic as
    // messages, so they land in the window alongside the transcript.
    let mut system_prompt_tokens: u64 = 0;
    let mut tool_def_tokens: u64 = 0;
    let mut tool_def_count: u64 = 0;
    // Cumulative tool-execution time and model-wait / thinking time, read from
    // the persisted event log so a replayed session reconstructs them.
    let mut tool_exec_ms: u64 = 0;
    let mut tool_exec_count: u64 = 0;
    // Success / failure split per tool + ranked failure reasons, from `tool_end`.
    let mut tool_failed_count: u64 = 0;
    let mut tool_ok_by_name: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut tool_fail_by_name: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    // label → (count, first sample message)
    let mut failure_reasons: std::collections::HashMap<&'static str, (u64, String)> =
        std::collections::HashMap::new();
    let mut model_wait_ms: u64 = 0;
    let mut model_think_ms: u64 = 0;
    // (turn_start ts, first token-delta ts, last thinking-delta ts, turn end ts)
    // while walking the event stream in seq order.
    let mut turn_start_ms: Option<i64> = None;
    let mut first_delta_ms: Option<i64> = None;
    let mut thinking_first_ms: Option<i64> = None;
    let mut thinking_last_ms: Option<i64> = None;
    // Compaction history: the `compaction` events emitted alongside the status
    // line. Collected in the same walk; structured fields are read directly,
    // no text parsing needed.
    let mut compactions: Vec<Value> = Vec::new();
    // External ACP takeover activity, from the same persisted event log.
    let mut acp_takeovers: u64 = 0;
    let mut acp_messages: u64 = 0;
    let mut acp_thoughts: u64 = 0;
    let mut acp_tools: u64 = 0;
    let mut acp_tools_completed: u64 = 0;
    let mut acp_usage_reports: u64 = 0;
    let mut acp_used_tokens: u64 = 0;
    let mut acp_context_size: u64 = 0;
    let mut acp_cost: f64 = 0.0;
    let mut acp_by_tool: std::collections::HashMap<String, u64> = std::collections::HashMap::new();

    for event in bus.history_since(0) {
        match event.kind.as_str() {
            "compaction" => {
                let payload = &event.payload;
                compactions.push(json!({
                    "ts": event.ts,
                    "seq": event.seq,
                    "before_tokens": payload.get("before_tokens").cloned().unwrap_or(Value::Null),
                    "after_tokens": payload.get("after_tokens").cloned().unwrap_or(Value::Null),
                    "compacted": payload.get("compacted").cloned().unwrap_or(Value::Null),
                }));
            }
            "context_fixed" => {
                let bytes = event
                    .payload
                    .get("system_prompt_bytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                system_prompt_tokens = bytes / 3;
                if let Some(defs) = event.payload.get("tool_defs").and_then(Value::as_array) {
                    tool_def_count = defs.len() as u64;
                    tool_def_tokens = defs
                        .iter()
                        .map(|d| serde_json::to_string(d).map(|s| s.len() as u64).unwrap_or(0))
                        .sum::<u64>()
                        / 3;
                }
            }
            "tool_end" => {
                let ms = event
                    .payload
                    .get("duration_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                tool_exec_ms += ms;
                tool_exec_count += 1;
                let name = event
                    .payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("(unknown)")
                    .to_string();
                let text = tool_result_text(event.payload.get("result"));
                let is_error = event
                    .payload
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if tool_failed(is_error, &text) {
                    tool_failed_count += 1;
                    *tool_fail_by_name.entry(name).or_insert(0) += 1;
                    let label = classify_tool_failure(&text);
                    let entry = failure_reasons.entry(label).or_insert((0, String::new()));
                    entry.0 += 1;
                    if entry.1.is_empty() {
                        entry.1 = failure_sample(&text);
                    }
                } else {
                    *tool_ok_by_name.entry(name).or_insert(0) += 1;
                }
            }
            "turn_start" => {
                turn_start_ms = Some(event.ts);
                first_delta_ms = None;
                thinking_first_ms = None;
                thinking_last_ms = None;
            }
            "thinking_delta" => {
                if thinking_first_ms.is_none() {
                    thinking_first_ms = Some(event.ts);
                }
                thinking_last_ms = Some(event.ts);
                if first_delta_ms.is_none() {
                    first_delta_ms = Some(event.ts);
                }
            }
            "message_delta" => {
                if first_delta_ms.is_none() {
                    first_delta_ms = Some(event.ts);
                }
            }
            "turn_end" => {
                if let Some(start) = turn_start_ms {
                    if let Some(first) = first_delta_ms {
                        model_wait_ms += (first - start).max(0) as u64;
                    }
                    if let (Some(tf), Some(tl)) = (thinking_first_ms, thinking_last_ms) {
                        model_think_ms += (tl - tf).max(0) as u64;
                    }
                }
                turn_start_ms = None;
                first_delta_ms = None;
                thinking_first_ms = None;
                thinking_last_ms = None;
            }
            "acp_started" => acp_takeovers += 1,
            "acp_message" => acp_messages += 1,
            "acp_thought" => acp_thoughts += 1,
            "acp_tool_start" => {
                acp_tools += 1;
                if let Some(name) = event.payload.get("name").and_then(Value::as_str) {
                    *acp_by_tool.entry(name.to_string()).or_insert(0) += 1;
                }
            }
            "acp_tool_update" => {
                if event.payload.get("status").and_then(Value::as_str) == Some("completed") {
                    acp_tools_completed += 1;
                }
            }
            "acp_usage" => {
                acp_usage_reports += 1;
                if let Some(used) = event.payload.get("used").and_then(Value::as_u64) {
                    acp_used_tokens = acp_used_tokens.max(used);
                }
                if let Some(size) = event.payload.get("size").and_then(Value::as_u64) {
                    acp_context_size = acp_context_size.max(size);
                }
                if let Some(amount) = event
                    .payload
                    .get("cost")
                    .and_then(|c| c.get("amount"))
                    .and_then(Value::as_f64)
                {
                    acp_cost = acp_cost.max(amount);
                }
            }
            _ => {}
        }
    }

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

    // Per-tool success / failure rows, busiest first; the panel shows a few.
    let mut tool_names: std::collections::HashSet<&String> = std::collections::HashSet::new();
    tool_names.extend(tool_ok_by_name.keys());
    tool_names.extend(tool_fail_by_name.keys());
    let mut by_tool: Vec<Value> = tool_names
        .into_iter()
        .map(|name| {
            let ok = tool_ok_by_name.get(name).copied().unwrap_or(0);
            let failed = tool_fail_by_name.get(name).copied().unwrap_or(0);
            json!({ "name": name, "ok": ok, "failed": failed, "total": ok + failed })
        })
        .collect();
    by_tool.sort_by(|a, b| {
        let av = a.get("total").and_then(Value::as_u64).unwrap_or(0);
        let bv = b.get("total").and_then(Value::as_u64).unwrap_or(0);
        bv.cmp(&av)
    });
    by_tool.truncate(8);
    // Ranked failure reasons (top 5), count desc then label for a stable order.
    let mut top_failures: Vec<Value> = failure_reasons
        .into_iter()
        .map(|(reason, (count, sample))| json!({ "reason": reason, "count": count, "sample": sample }))
        .collect();
    top_failures.sort_by(|a, b| {
        let av = a.get("count").and_then(Value::as_u64).unwrap_or(0);
        let bv = b.get("count").and_then(Value::as_u64).unwrap_or(0);
        bv.cmp(&av).then_with(|| {
            let ar = a.get("reason").and_then(Value::as_str).unwrap_or("");
            let br = b.get("reason").and_then(Value::as_str).unwrap_or("");
            ar.cmp(br)
        })
    });
    top_failures.truncate(5);
    let tool_success_pct = if tool_exec_count > 0 {
        (tool_exec_count - tool_failed_count) as f64 / tool_exec_count as f64 * 100.0
    } else {
        0.0
    };

    // Compaction history was collected in the single event walk above.
    stats.compactions = compactions.len() as u64;
    stats.last_compaction = compactions.last().cloned();
    stats.tokens_before_last_compaction = compactions
        .last()
        .and_then(|value| value.get("before_tokens").and_then(Value::as_u64));

    // Current window pressure: fixed per-build overhead (system prompt + tool
    // definitions) + the transcript (real usage + estimated remainder). The
    // provider sees all three on every request, so the honest window total
    // includes the overhead, not just the transcript.
    let fixed_tokens = system_prompt_tokens + tool_def_tokens;
    let transcript_tokens = stats.total_tokens.max(0) as u64 + stats.estimated_other_tokens;
    stats.estimated_context_tokens = transcript_tokens;
    let window = MODEL_CONTEXT_WINDOW;
    let window_tokens = (fixed_tokens + transcript_tokens).min(window);
    let threshold_tokens = (window as f64 * cfg.compaction_threshold_ratio) as u64;
    let retain_tokens = (window as f64 * cfg.compaction_retain_ratio) as u64;
    let usage_pct = (window_tokens as f64 / window as f64 * 100.0).min(100.0);
    // Cache efficiency from the provider's own cumulative counters.
    let cache_total = stats.cache_read_tokens + stats.cache_write_tokens + stats.input_tokens;
    let cache_hit_pct = if cache_total > 0 {
        stats.cache_read_tokens as f64 / cache_total as f64 * 100.0
    } else {
        0.0
    };
    let mut acp_by_tool_rank: Vec<Value> = acp_by_tool
        .into_iter()
        .map(|(name, count)| json!({ "name": name, "count": count }))
        .collect();
    acp_by_tool_rank.sort_by(|a, b| {
        let ac = a.get("count").and_then(Value::as_u64).unwrap_or(0);
        let bc = b.get("count").and_then(Value::as_u64).unwrap_or(0);
        bc.cmp(&ac).then_with(|| {
            a.get("name").and_then(Value::as_str).unwrap_or("")
                .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
        })
    });
    acp_by_tool_rank.truncate(8);
    let model_ms = model_wait_ms + model_think_ms;
    let tok_per_s = if model_wait_ms > 0 {
        stats.output_tokens as f64 / (model_wait_ms as f64 / 1000.0)
    } else {
        0.0
    };

    Ok(json!({
        "window": window,
        "threshold_tokens": threshold_tokens,
        "retain_tokens": retain_tokens,
        "compaction_enabled": cfg.compaction_enabled,
        "estimated_context_tokens": stats.estimated_context_tokens,
        "window_tokens": window_tokens,
        "fixed_tokens": fixed_tokens,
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
        // Approximate token composition by source, for the donut chart. The two
        // `fixed_*` slices are read from the `context_fixed` snapshot; the rest
        // are estimated from the transcript.
        "composition": {
            "fixed_system_prompt": system_prompt_tokens,
            "fixed_tool_defs": tool_def_tokens,
            "tool_def_count": tool_def_count,
            "user": comp_user,
            "assistant": comp_assistant_text,
            "reasoning": comp_reasoning,
            "tool_results": comp_tool_results,
        },
        // Timing / throughput, all derived from the persisted event log and the
        // provider usage counters — nothing here is estimated by the frontend.
        "timing": {
            "tool_exec_ms": tool_exec_ms,
            "tool_exec_count": tool_exec_count,
            "model_wait_ms": model_wait_ms,
            "model_think_ms": model_think_ms,
            "model_ms": model_ms,
            "total_ms": model_ms + tool_exec_ms,
        },
        "throughput_tok_per_s": (tok_per_s * 10.0).round() / 10.0,
        "cache_hit_pct": (cache_hit_pct * 10.0).round() / 10.0,
        // Tool execution outcomes: how many calls succeeded, which tools failed,
        // and the top 5 reason buckets (see `classify_tool_failure`).
        "tool_exec": {
            "total": tool_exec_count,
            "ok": tool_exec_count.saturating_sub(tool_failed_count),
            "failed": tool_failed_count,
            "success_pct": (tool_success_pct * 10.0).round() / 10.0,
            "by_tool": by_tool,
            "top_failures": top_failures,
        },
        // Tool-result token ranking (descending).
        "tool_rank": tool_rank,
        // External ACP agent activity. Its usage_update tokens are the external
        // agent's own reported context window, kept separate from the built-in
        // agent's cumulative provider_tokens.
        "acp": {
            "takeovers": acp_takeovers,
            "messages": acp_messages,
            "thoughts": acp_thoughts,
            "tools": acp_tools,
            "tools_completed": acp_tools_completed,
            "usage_reports": acp_usage_reports,
            "used_tokens": acp_used_tokens,
            "context_size": acp_context_size,
            "cost": acp_cost,
            "by_tool": acp_by_tool_rank,
        },
        // Tiered compaction: what unloading / fold blocks hold back, and how
        // much the raw transcript would cost without them.
        "tiered": {
            "mode": if tiered { "tiered" } else { "mask_summary" },
            "raw_transcript_tokens": raw_tokens,
            "unloaded_results": blob_count,
            "unloaded_tokens": blob_tokens,
            "blocks": {
                "tier1": block_counts[1],
                "tier2": block_counts[2],
                "tier3": block_counts[3],
            },
        },
        "compactions": compactions,
        "compaction_count": stats.compactions,
        "last_compaction": stats.last_compaction,
        "updated_at": now_ms(),
    }))
}
