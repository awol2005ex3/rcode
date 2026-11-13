//! Assembles the two `.agents` extension points into what an Agent needs:
//! a system-prompt addon and a list of extra `AgentTool`s. Also produces the
//! read-only discovery report used by the Web panel.
//!
//! Everything is re-scanned from disk whenever an Agent is built (first prompt
//! of a session, or after `Session::invalidate()`), so editing `.agents` needs
//! no process restart — just the panel's reload action.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rpi_agent::AgentTool;
use serde_json::{Value, json};

use crate::mcp;
use crate::skills::{self, SkillTool};
use crate::tools::{ToolRuntime, wrap_tool};

pub struct Capabilities {
    /// Appended after the configured system prompt and the shell hint.
    pub system_prompt: String,
    pub extra_tools: Vec<Arc<dyn AgentTool>>,
    /// Payload of the persisted `agents_loaded` event.
    pub event: Value,
}

pub async fn load(
    workspace: &Path,
    runtime: &ToolRuntime,
    connect_timeout: Duration,
) -> Capabilities {
    let skills = Arc::new(skills::discover(workspace));
    let system_prompt = skills::prompt_section(&skills);
    let skill_names: Vec<String> = skills.iter().map(|s| s.name.clone()).collect();

    let mut extra_tools: Vec<Arc<dyn AgentTool>> = Vec::new();
    if !skills.is_empty() {
        // Purely local and read-only: no approval gate needed.
        extra_tools.push(Arc::new(SkillTool::new(skills.clone())));
    }

    let (mcp_tools, servers, errors) = mcp::connect_servers(workspace, connect_timeout).await;
    let mcp_names: Vec<String> = mcp_tools.iter().map(|tool| tool.name()).collect();
    for tool in mcp_tools {
        // MCP servers are arbitrary external processes/endpoints: every call
        // goes through the human approval gate unless auto-approve is on.
        extra_tools.push(wrap_tool(Arc::new(tool), runtime, true));
    }

    let event = json!({
        "skills": skill_names,
        "mcp_tools": mcp_names,
        "mcp_servers": servers,
        "errors": errors,
    });
    Capabilities {
        system_prompt,
        extra_tools,
        event,
    }
}

/// Static discovery only — never spawns an MCP process. Used by
/// `GET /api/agents` so the panel can show what *would* be loaded.
pub fn report(workspace: &Path) -> Value {
    let skills = skills::discover(workspace);
    let roots: Vec<Value> = skills::roots(workspace)
        .into_iter()
        .map(|(path, kind)| {
            json!({
                "kind": kind,
                "path": path.to_string_lossy(),
                "skills": path.join("skills").is_dir(),
                "mcp": path.join("mcp.json").is_file(),
            })
        })
        .collect();
    let (servers, errors) = mcp::configs_view(workspace);
    json!({
        "workspace": workspace.to_string_lossy(),
        "roots": roots,
        "builtin_tools": crate::tools::builtin_tool_views(workspace),
        "skills": skills.iter().map(|s| s.view()).collect::<Vec<_>>(),
        "mcp_servers": servers,
        "errors": errors,
    })
}
