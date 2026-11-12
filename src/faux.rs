//! Offline demo provider script.
//!
//! `FauxScript` keeps its step queue behind an `Arc<Mutex<..>>`, so cloning it
//! gives us a handle we can reset before every prompt. Each stream_simple call
//! consumes exactly one step; a tool-calling turn makes the agent loop ask the
//! model again, hence one step per turn.

use rpi_ai::providers::faux::FauxStep;
use serde_json::json;

use crate::tools::shell_kind;

/// A deterministic five-turn run: list → read → write (approval + diff) →
/// bash (approval) → final answer. Exercises every Web surface without a key.
pub fn demo_steps(user_text: &str) -> Vec<FauxStep> {
    let topic = user_text.trim().chars().take(60).collect::<String>();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let shell = shell_kind();
    vec![
        FauxStep::tool_call("ls", json!({ "path": "." })),
        FauxStep::tool_call("read", json!({ "path": "Cargo.toml" })),
        FauxStep::tool_call(
            "write",
            json!({
                "path": "RCODE_NOTES.md",
                "content": format!(
                    "# rcode 会话笔记\n\n> 由 faux provider 生成的演示文件，用于展示权限确认与 diff 视图。\n\n- 生成标记（Unix ms）：{stamp}\n\n## 本轮任务\n\n{topic}\n\n## 观察\n\n- rpi-agent 负责循环、事件与取消\n- rpi-tools 提供 read / write / {shell_tool} 等真实工具（当前 shell：{shell_label}）\n- 会话以 append-only JSONL 事件流持久化，可回放\n"
                , shell_tool = shell.tool_name(), shell_label = shell.label())
            }),
        ),
        FauxStep::tool_call(
            shell.tool_name(),
            json!({ "command": shell.demo_command(), "timeout": 10 }),
        ),
        FauxStep::text(format!(
            "我检查了工作区，读取了 `Cargo.toml`，并写入了一份会话笔记。\n\n\
             - **工作区**：基于 `rpi-ai` / `rpi-agent` / `rpi-tools` 的 Rust 工程\n\
             - **变更**：新增 `RCODE_NOTES.md`（右侧「变更」标签可查看 diff）\n\
             - **验证**：执行了一条只读 shell 命令，输出见工具时间线\n\n\
             本轮请求：**{topic}**\n\n\
             这是 `faux` 离线演示模式。到「设置」里填入任意 OpenAI 兼容服务的 \
             Base URL / 模型 / API Key，即可切换成真实编码 Agent。\n\n```rust\n// 会话恢复：把 rpi 的 AgentMessage 序列化后重新注入\nAgentBuilder::new().messages(saved_messages).stream_fn(stream_fn).build()?\n```"
        )),
    ]
}
