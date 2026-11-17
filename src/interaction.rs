//! Built-in interaction tools: a structured task list and a way to ask the
//! user multiple-choice questions mid-run. Both are data-only — they emit a
//! WireEvent for the browser and return a short acknowledgement to the model;
//! the state itself lives in the append-only event log, replayed by the Web UI.
//!
//! `todo_write` is synchronous (last-write-wins full-list replacement).
//! `ask_user_question` is asynchronous: it emits `question_request`, awaits a
//! oneshot from the `QuestionBroker` (resolved by POST /answer), then emits
//! `question_resolved` and hands the answers back as a normal tool result —
//! the same shape as the approval gate in `tools.rs`, minus the allow/deny.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use rpi_ai::Tool;
use rpi_ai::types::Schema;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::events::{SharedBus, SharedQuestions};
use crate::protocol::now_ms;

/// How long an `ask_user_question` call waits for the user before giving up.
/// Longer than the tool-approval wait because a human may be away from the UI.
const QUESTION_TIMEOUT_SECS: u64 = 300;
/// Hard caps so a misbehaving model cannot flood the transcript with a huge
/// checklist or question bank.
const MAX_TODOS: usize = 50;
const MAX_QUESTIONS: usize = 12;
const MAX_OPTIONS_PER_QUESTION: usize = 12;

/// Write / replace the current task checklist. Emits one `todo_update` event;
/// the browser keeps the latest list and clears it on the next user message.
pub struct TodoTool {
    schema: Tool,
    bus: SharedBus,
}

impl TodoTool {
    pub fn new(bus: SharedBus) -> Self {
        Self {
            schema: Tool {
                name: "todo_write".into(),
                description: "Record and update a structured task checklist for the current request. \
                              Pass the COMPLETE list every time: earlier lists are replaced. Each item has \
                              `content` (a short imperative line) and `status` (pending | in_progress | completed). \
                              Use it for multi-step work so the user can watch progress; mark exactly one item \
                              in_progress while working, then completed when done."
                    .into(),
                parameters: Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "todos": {
                            "type": "array",
                            "description": "The complete task list, replacing any previous list.",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "content": { "type": "string", "description": "What the task is" },
                                    "status": {
                                        "type": "string",
                                        "enum": ["pending", "in_progress", "completed"],
                                        "description": "pending (not started) | in_progress (now) | completed (done)"
                                    }
                                },
                                "required": ["content", "status"]
                            }
                        }
                    },
                    "required": ["todos"]
                })),
                constrained_sampling: None,
            },
            bus,
        }
    }
}

#[async_trait]
impl AgentTool for TodoTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "todo_write"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let raw = params.get("todos").and_then(|v| v.as_array());
        let Some(raw) = raw else {
            return Ok(AgentToolResult::text(
                "todo_write 需要 todos 数组（每项是 {content, status}）。",
            ));
        };

        // Normalise + validate: trim content, keep only known statuses, cap size.
        let mut todos: Vec<Value> = Vec::new();
        for item in raw.iter().take(MAX_TODOS) {
            let content = item.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
            if content.is_empty() {
                continue;
            }
            let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("pending");
            let status = match status {
                "in_progress" | "completed" => status,
                _ => "pending",
            };
            todos.push(json!({ "content": content, "status": status }));
        }

        let completed = todos.iter().filter(|t| t["status"] == "completed").count();
        let in_progress = todos.iter().filter(|t| t["status"] == "in_progress").count();
        let total = todos.len();
        self.bus.emit("todo_update", json!({ "todos": todos }));
        Ok(AgentToolResult::text(format!(
            "任务清单已更新：{completed}/{total} 已完成，{in_progress} 项进行中。"
        )))
    }
}

/// Ask the user one or more structured questions and wait for their answers.
pub struct AskUserTool {
    schema: Tool,
    bus: SharedBus,
    questions: SharedQuestions,
}

impl AskUserTool {
    pub fn new(bus: SharedBus, questions: SharedQuestions) -> Self {
        Self {
            schema: Tool {
                name: "ask_user_question".into(),
                description: "Ask the user one or more questions and WAIT for their answers before continuing. \
                              Use this when a decision is genuinely the user's to make (choice between approaches, \
                              ambiguous requirements, confirmation before a risky step). For each question supply a \
                              stable `id`, the `question` text, an optional short `header`, and optional `options` \
                              (each with `label` and optional `description`). Set `multi_select: true` to allow more \
                              than one option. The user's answers come back as a tool result — continue based on them."
                    .into(),
                parameters: Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "questions": {
                            "type": "array",
                            "description": "Questions to ask the user in one batch.",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string", "description": "Stable id echoed back in the answer" },
                                    "question": { "type": "string", "description": "The question text" },
                                    "header": { "type": "string", "description": "Optional short label (<= 12 chars)" },
                                    "options": {
                                        "type": "array",
                                        "description": "Optional choices; when omitted the user types free text.",
                                        "items": {
                                            "type": "object",
                                            "properties": {
                                                "label": { "type": "string", "description": "Option label the user picks" },
                                                "description": { "type": "string", "description": "Optional explanation" }
                                            },
                                            "required": ["label"]
                                        }
                                    },
                                    "multi_select": {
                                        "type": "boolean",
                                        "description": "Allow selecting more than one option (default false)"
                                    }
                                },
                                "required": ["id", "question"]
                            }
                        }
                    },
                    "required": ["questions"]
                })),
                constrained_sampling: None,
            },
            bus,
            questions,
        }
    }
}

#[async_trait]
impl AgentTool for AskUserTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "ask_user_question"
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let raw = params.get("questions").and_then(|v| v.as_array());
        let Some(raw) = raw else {
            return Ok(AgentToolResult::text(
                "ask_user_question 需要 questions 数组。",
            ));
        };

        // Normalise questions so the browser always gets a predictable shape.
        let mut questions: Vec<Value> = Vec::new();
        for (i, q) in raw.iter().take(MAX_QUESTIONS).enumerate() {
            let text = q.get("question").and_then(|v| v.as_str()).unwrap_or("").trim();
            if text.is_empty() {
                continue;
            }
            let id = q
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("q{}", i + 1));
            let header = q
                .get("header")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .take(12)
                .collect::<String>();
            let multi_select = q.get("multi_select").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut options: Vec<Value> = Vec::new();
            if let Some(raw_opts) = q.get("options").and_then(|v| v.as_array()) {
                for opt in raw_opts.iter().take(MAX_OPTIONS_PER_QUESTION) {
                    let label = opt.get("label").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if label.is_empty() {
                        continue;
                    }
                    let description = opt
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    options.push(json!({ "label": label, "description": description }));
                }
            }
            questions.push(json!({
                "id": id,
                "question": text,
                "header": header,
                "options": options,
                "multi_select": multi_select,
            }));
        }
        if questions.is_empty() {
            return Ok(AgentToolResult::text("没有有效的问题可提问。"));
        }

        let request_id = format!("q-{}", Uuid::new_v4().simple());
        self.bus.emit(
            "question_request",
            json!({
                "request_id": request_id,
                "tool_call_id": tool_call_id,
                "questions": questions,
                "ts": now_ms(),
            }),
        );
        let receiver = self.questions.register(&request_id);

        enum Answer {
            Answered(Value),
            Cancelled,
            Timeout,
        }
        let answer = tokio::select! {
            _ = signal.cancelled() => Answer::Cancelled,
            got = receiver => match got {
                Ok(v) if !v.is_null() => Answer::Answered(v),
                _ => Answer::Cancelled,
            },
            _ = tokio::time::sleep(Duration::from_secs(QUESTION_TIMEOUT_SECS)) => Answer::Timeout,
        };

        let (answers, reason) = match answer {
            Answer::Answered(v) => (v.clone(), "用户已回答"),
            Answer::Cancelled => (json!([]), "任务已中断或提问被撤回"),
            Answer::Timeout => (json!([]), "等待用户回答超时"),
        };
        self.bus.emit(
            "question_resolved",
            json!({
                "request_id": request_id,
                "tool_call_id": tool_call_id,
                "answers": answers,
                "reason": reason,
            }),
        );

        // Hand the answers back as a normal tool result so the model continues
        // from the user's actual choices. Never throw (avoids retry storms).
        Ok(AgentToolResult::text(format!(
            "{reason}。用户回答（JSON）：{}",
            serde_json::to_string(&answers).unwrap_or_else(|_| "[]".into())
        )))
    }
}

/// Compact name/description/approval views for the capabilities panel. These
/// are built-ins like the file tools, so they show up under `builtin_tools`.
pub fn tool_views() -> Vec<Value> {
    vec![
        json!({
            "name": "todo_write",
            "description": "Record and update a structured task checklist for the current request.",
            "approval": false,
        }),
        json!({
            "name": "ask_user_question",
            "description": "Ask the user structured questions and wait for their answers.",
            "approval": false,
        }),
    ]
}
