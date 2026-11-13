//! Session transcript export: render the persisted `AgentMessage` stream as a
//! portable Markdown document.
//!
//! The `messages` table is the authoritative transcript (the same data that
//! feeds `AgentBuilder::messages`), so the export reads it directly instead of
//! reconstructing the UI from the event log — no delta stitching, and nothing
//! that was never committed can leak in. Formatting follows the same shape as
//! dsh's session-log export: user turns as quote blocks, the final assistant
//! reply as plain Markdown, and the in-between activity (interim commentary +
//! tool calls/results) collapsed into `<details>` sections.

use rpi_agent::AgentMessage;
use rpi_ai::{Content, UserContent};

use crate::protocol::SessionMeta;

const UNTITLED: &str = "未命名会话";

/// One conversational segment inside a turn.
enum Segment {
    User(String),
    /// Interim or final assistant text. `has_tool_calls` marks the message as
    /// transitional: a turn's final reply must be a plain text message.
    Assistant { text: String, has_tool_calls: bool, error: Option<String> },
    Tool {
        call_id: String,
        name: String,
        args: String,
        result: Option<ToolResult>,
    },
}

struct ToolResult {
    text: String,
    is_error: bool,
}

/// Render one session as Markdown ending in exactly one newline.
pub fn format_session_markdown(meta: &SessionMeta, messages: &[AgentMessage]) -> String {
    let mut sections = vec![format!("# {}", normalize_title(&meta.title))];
    sections.push(metadata_block(meta, messages));

    for turn in collect_turns(messages) {
        let final_index = final_reply_index(&turn);
        let end = final_index.unwrap_or(turn.len());

        let mut pending: Vec<&Segment> = Vec::new();
        for segment in turn.iter().take(end) {
            if let Segment::User(text) = segment {
                if !pending.is_empty() {
                    sections.push(collapsible(&pending));
                    pending.clear();
                }
                sections.push(quote(text));
            } else {
                pending.push(segment);
            }
        }
        if !pending.is_empty() {
            sections.push(collapsible(&pending));
        }
        if let Some(idx) = final_index {
            if let Segment::Assistant { text, error, .. } = &turn[idx] {
                let body = close_unfinished_fence(&trim_blank_edges(text));
                if !body.is_empty() {
                    sections.push(body);
                }
                if let Some(message) = error {
                    sections.push(format!("> ⚠️ 模型错误：{}", message.replace('\n', " ")));
                }
            }
        }
    }

    let mut out = sections.join("\n\n");
    while out.ends_with('\n') || out.ends_with(' ') {
        out.pop();
    }
    out.push('\n');
    out
}

// ---------------------------------------------------------------------------
// turn assembly
// ---------------------------------------------------------------------------

fn collect_turns(messages: &[AgentMessage]) -> Vec<Vec<Segment>> {
    let mut turns: Vec<Vec<Segment>> = Vec::new();
    for message in messages {
        match message {
            AgentMessage::User(user) => {
                let text = user_text(user);
                let mut turn = Vec::new();
                if !text.trim().is_empty() {
                    turn.push(Segment::User(text));
                }
                turns.push(turn);
            }
            AgentMessage::Assistant(assistant) => {
                let Some(turn) = turns.last_mut() else { continue };
                let text = Content::text_only(&assistant.content, "\n");
                let has_tool_calls = assistant
                    .content
                    .iter()
                    .any(|c| matches!(c, Content::ToolCall(_)));
                // The message's own text renders before its tool calls: the
                // model's commentary always precedes the actions in reading order.
                if !text.trim().is_empty() || !has_tool_calls {
                    turn.push(Segment::Assistant {
                        text,
                        has_tool_calls,
                        error: assistant.error_message.clone(),
                    });
                }
                for content in &assistant.content {
                    if let Content::ToolCall(call) = content {
                        turn.push(Segment::Tool {
                            call_id: call.id.clone(),
                            name: call.name.clone(),
                            args: serde_json::to_string_pretty(&call.arguments)
                                .unwrap_or_else(|_| "{}".into()),
                            result: None,
                        });
                    }
                }
            }
            AgentMessage::ToolResult(result) => {
                let Some(turn) = turns.last_mut() else { continue };
                let entry = turn.iter_mut().rev().find(|segment| {
                    matches!(segment, Segment::Tool { call_id, result: None, .. }
                        if call_id == &result.tool_call_id)
                });
                if let Some(Segment::Tool { result: slot, .. }) = entry {
                    *slot = Some(ToolResult {
                        text: Content::text_only(&result.content, "\n"),
                        is_error: result.is_error,
                    });
                }
            }
            AgentMessage::Custom(_) => {}
        }
    }
    turns.retain(|turn| !turn.is_empty());
    turns
}

/// The turn's final reply: the last assistant segment without tool calls.
fn final_reply_index(turn: &[Segment]) -> Option<usize> {
    match turn.last() {
        Some(Segment::Assistant { has_tool_calls: false, .. }) => Some(turn.len() - 1),
        _ => None,
    }
}

fn user_text(user: &rpi_ai::UserMessage) -> String {
    match &user.content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(blocks) => Content::text_only(blocks, "\n"),
    }
}

// ---------------------------------------------------------------------------
// rendering
// ---------------------------------------------------------------------------

fn normalize_title(title: &str) -> String {
    let line = title.replace(['\r', '\n'], " ").trim().to_string();
    if line.is_empty() { UNTITLED.into() } else { line }
}

fn metadata_block(meta: &SessionMeta, messages: &[AgentMessage]) -> String {
    let tools = messages
        .iter()
        .filter(|m| matches!(m, AgentMessage::ToolResult(_)))
        .count();
    format!(
        "- 会话 ID：`{}`\n- 工作区：`{}`\n- 模型：{} · {}\n- 创建时间：{} (UTC)\n- 导出时间：{} (UTC)\n- 消息数：{} 条（工具调用 {} 次）",
        meta.id,
        meta.workspace,
        meta.provider,
        meta.model,
        format_ts(meta.created_at),
        format_ts(now_millis()),
        messages.len(),
        tools,
    )
}

fn collapsible(segments: &[&Segment]) -> String {
    let count = segments.len();
    let summary = if count == 1 {
        "1 条中间记录".to_string()
    } else {
        format!("{count} 条中间记录")
    };
    let body = segments.iter().map(|s| render_segment(s)).collect::<Vec<_>>().join("\n\n");
    format!("<details><summary>{summary}</summary>\n\n{body}\n\n</details>")
}

fn render_segment(segment: &Segment) -> String {
    match segment {
        Segment::User(text) => quote(text),
        Segment::Assistant { text, error, .. } => {
            let body = escape_details_outside_fences(&close_unfinished_fence(&trim_blank_edges(text)));
            let mut out = format!("**助手**\n\n{body}");
            if let Some(message) = error {
                out.push_str(&format!("\n\n> ⚠️ 模型错误：{}", message.replace('\n', " ")));
            }
            out
        }
        Segment::Tool { name, args, result, .. } => {
            let mut out = format!("**工具：`{name}`**\n\n{}", fenced(args, "json"));
            match result {
                None => out.push_str("\n\n**结果**\n\n（无结果记录）"),
                Some(ToolResult { text, is_error }) => {
                    let heading = if *is_error { "**结果（错误）**" } else { "**结果**" };
                    let body = if text.trim().is_empty() { "（无输出）".to_string() } else { fenced(text, "") };
                    out.push_str(&format!("\n\n{heading}\n\n{body}"));
                }
            }
            out
        }
    }
}

fn quote(text: &str) -> String {
    let normalized = text.replace('\r', "").trim_end_matches('\n').to_string();
    normalized
        .split('\n')
        .map(|line| if line.is_empty() { ">".to_string() } else { format!("> {line}") })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A fenced block long enough to survive any backtick run inside `content`.
fn fenced(content: &str, language: &str) -> String {
    let content = content.trim_end_matches(['\n', ' ']);
    let longest = content
        .split(|c: char| c != '`')
        .map(|run| run.len())
        .max()
        .unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}{language}\n{content}\n{fence}")
}

fn trim_blank_edges(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut start = 0;
    let mut end = lines.len();
    while start < end && lines[start].trim().is_empty() {
        start += 1;
    }
    while end > start && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    lines[start..end].join("\n")
}

// ---------------------------------------------------------------------------
// code-fence scanning (a narrow Markdown block heuristic, not a parser)
// ---------------------------------------------------------------------------

fn opens_fence(line: &str) -> Option<(char, usize)> {
    let indented = line.len() - line.trim_start_matches(' ').len();
    if indented > 3 {
        return None;
    }
    let rest = &line[indented..];
    let marker = rest.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let len = rest.chars().take_while(|&c| c == marker).count();
    if len < 3 {
        return None;
    }
    if marker == '`' && rest.contains('`') {
        // An info string containing backticks can never open a fence.
        return None;
    }
    Some((marker, len))
}

fn closes_fence(line: &str, fence: (char, usize)) -> bool {
    let indented = line.len() - line.trim_start_matches(' ').len();
    if indented > 3 {
        return false;
    }
    let rest = &line[indented..];
    let len = rest.chars().take_while(|&c| c == fence.0).count();
    len >= fence.1 && rest[len..].trim().is_empty()
}

/// Close an assistant message that ended inside an open code fence so the next
/// section (or the generated `</details>`) cannot be swallowed by that block.
fn close_unfinished_fence(markdown: &str) -> String {
    let mut fence: Option<(char, usize)> = None;
    for line in markdown.split('\n') {
        match fence {
            Some(f) => {
                if closes_fence(line, f) {
                    fence = None;
                }
            }
            None => fence = opens_fence(line),
        }
    }
    match fence {
        None => markdown.to_string(),
        Some((ch, len)) => {
            let trimmed = markdown.trim_end_matches(['\n', ' ']);
            format!("{trimmed}\n{}", ch.to_string().repeat(len))
        }
    }
}

/// Escape generated `</details>`/`<summary>` lookalikes outside fenced code so
/// assistant commentary cannot break out of the collapsible wrapper.
fn escape_details_outside_fences(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut fence: Option<(char, usize)> = None;
    for (i, line) in markdown.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        match fence {
            Some(f) => {
                out.push_str(line);
                if closes_fence(line, f) {
                    fence = None;
                }
            }
            None => match opens_fence(line) {
                Some(f) => {
                    out.push_str(line);
                    fence = Some(f);
                }
                None => out.push_str(&escape_details_tags(line)),
            },
        }
    }
    out
}

fn escape_details_tags(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let tag = line[i + 1..].trim_start();
            let name_len = tag.chars().take_while(|c| c.is_ascii_alphanumeric()).count();
            // `/summary` starts with `/`, not alphanumeric: probe it separately.
            let name = if tag.starts_with('/') { &tag[1..] } else { tag };
            let name = &name[..name_len.min(name.len())];
            if matches!(name, "details" | "summary") {
                out.push_str("&lt;");
                i += 1;
                continue;
            }
        }
        let Some(ch) = line[i..].chars().next() else { break };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// ---------------------------------------------------------------------------
// time + filename helpers (no chrono dependency)
// ---------------------------------------------------------------------------

/// Unix-ms → `YYYY-MM-DD HH:MM:SS` in UTC, via Howard Hinnant's civil-from-days.
fn format_ts(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60,
    )
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Replace Windows-illegal filename characters; keeps CJK text intact.
pub fn export_filename(title: &str) -> String {
    let clean: String = title
        .replace(['\\', '/', ':', '*', '?', '"', '<', '>', '|'], "_")
        .trim()
        .chars()
        .take(60)
        .collect();
    let clean = clean.trim().replace(' ', "-");
    if clean.is_empty() {
        "rcode-session.md".into()
    } else {
        format!("rcode-{clean}.md")
    }
}

/// `(ASCII fallback, RFC 5987 encoded)` for the Content-Disposition header.
/// The ASCII part stays pure ASCII so the header value always parses.
pub fn content_disposition(title: &str) -> (String, String) {
    let filename = export_filename(title);
    let ascii = "rcode-session.md".to_string();
    let mut encoded = String::with_capacity(filename.len() * 3);
    for byte in filename.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    (ascii, encoded)
}
