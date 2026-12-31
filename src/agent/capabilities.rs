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

/// Merge discovered skills with DB-backed ones. A workspace-DB skill ("ws-db")
/// shadows a same-named `.agents` file — once an admin converts a card, the DB
/// is authoritative. The global registry still loses to `.agents` files
/// (invariant 23).
pub(crate) fn merge_skills(
    discovered: Vec<crate::skills::Skill>,
    managed: &[crate::skills::Skill],
) -> Vec<crate::skills::Skill> {
    let mut out = discovered;
    for ms in managed.iter().filter(|s| s.source == "ws-db") {
        match out.iter().position(|s| s.name == ms.name) {
            Some(pos) => out[pos] = ms.clone(),
            None => out.push(ms.clone()),
        }
    }
    for ms in managed.iter().filter(|s| s.source != "ws-db") {
        if !out.iter().any(|s| s.name == ms.name) {
            out.push(ms.clone());
        }
    }
    out
}

pub async fn load(
    workspace: &Path,
    runtime: &ToolRuntime,
    connect_timeout: Duration,
    managed_mcp: &[crate::protocol::McpEntry],
    managed_skills: &[crate::skills::Skill],
) -> Capabilities {
    let skills = Arc::new(merge_skills(skills::discover(workspace), managed_skills));
    let system_prompt = skills::prompt_section(&skills);
    let skill_names: Vec<String> = skills.iter().map(|s| s.name.clone()).collect();

    let mut extra_tools: Vec<Arc<dyn AgentTool>> = Vec::new();
    if !skills.is_empty() {
        // Purely local and read-only: no approval gate needed.
        extra_tools.push(Arc::new(SkillTool::new(skills.clone())));
    }

    let (mcp_tools, servers, errors) =
        mcp::connect_servers_with_managed(workspace, connect_timeout, managed_mcp).await;
    let mcp_names: Vec<String> = mcp_tools.iter().map(|tool| tool.name()).collect();
    for tool in mcp_tools {
        // MCP servers are arbitrary external processes/endpoints: every call
        // goes through the human approval gate unless auto-approve is on.
        extra_tools.push(wrap_tool(Arc::new(tool), runtime, true));
    }

    // Workspace-root AGENTS.md is inlined into the system prompt. Surface its
    // loaded size so the timeline / capabilities panel can prove it happened —
    // a silently-inlined instruction file is otherwise invisible to the user.
    let agents_md = read_workspace_agents_md(workspace);
    let agents_md_bytes = agents_md.len() as u64;

    let event = json!({
        "skills": skill_names,
        "mcp_tools": mcp_names,
        "mcp_servers": servers,
        "errors": errors,
        "agents_md_bytes": agents_md_bytes,
    });
    Capabilities {
        system_prompt: system_prompt + &agents_md,
        extra_tools,
        event,
    }
}

/// Upper bound on the workspace `AGENTS.md` inlined into the system prompt.
/// The cap only guards against someone parking a huge document at the root and
/// ballooning every session's context; larger files are truncated, not dropped.
const MAX_AGENTS_MD_BYTES: u64 = 64 * 1024;

/// Read the workspace-root `AGENTS.md` (project instructions) as a labelled
/// system-prompt section. Returns an empty string when it is absent, empty, or
/// unreadable, so nothing extra is appended for workspaces without one. The
/// path is joined on the session's own workspace root, so the instructions
/// always match the workspace the agent's tools run in (see invariant 18).
pub(crate) fn read_workspace_agents_md(workspace: &Path) -> String {
    let path = workspace.join("AGENTS.md");
    let Ok(meta) = std::fs::metadata(&path) else {
        return String::new();
    };
    if !meta.is_file() || meta.len() == 0 {
        return String::new();
    }
    let truncated = meta.len() > MAX_AGENTS_MD_BYTES;
    let Ok(text) = std::fs::read_to_string(&path) else {
        // Non-UTF8 or unreadable: skip rather than fail the build.
        tracing::warn!("AGENTS.md unreadable, skipped: {}", path.display());
        return String::new();
    };
    let mut body = text.trim().to_string();
    if body.is_empty() {
        return String::new();
    }
    if truncated {
        // Keep the head; the tail of an oversized instruction file is least load-bearing.
        let cut = body
            .char_indices()
            .map(|(i, _)| i)
            .take_while(|&i| (i as u64) < MAX_AGENTS_MD_BYTES)
            .last()
            .unwrap_or(0);
        body.truncate(cut);
        body.push_str("\n\n<!-- AGENTS.md truncated (exceeds 64 KiB) -->");
    }
    format!("\n# Workspace instructions (AGENTS.md)\n\n{body}")
}

/// Static discovery only — never spawns an MCP process. Used by
/// `GET /api/agents` so the panel can show what *would* be loaded.
/// Managed (config.sqlite) skills are merged in, mirroring `load()`'s merge,
/// so an imported-and-authorised skill shows up in the capabilities panel.
pub fn report(workspace: &Path, managed_skills: &[crate::skills::Skill]) -> Value {
    let skills = merge_skills(skills::discover(workspace), managed_skills);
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
    let agents_md_bytes = read_workspace_agents_md(workspace).len() as u64;
    let subagents: Vec<Value> = crate::agent::subagent::discover(workspace)
        .iter()
        .map(|d| d.view())
        .collect();
    let mut builtin_tools = crate::tools::builtin_tool_views(workspace);
    builtin_tools.extend(crate::interaction::tool_views());
    builtin_tools.extend(crate::agent::subagent::tool_views());
    builtin_tools.extend(crate::agent::memory::tool_views());
    json!({
        "workspace": workspace.to_string_lossy(),
        "roots": roots,
        "agents_md_bytes": agents_md_bytes,
        "builtin_tools": builtin_tools,
        "skills": skills.iter().map(|s| s.view()).collect::<Vec<_>>(),
        "mcp_servers": servers,
        "subagents": subagents,
        "errors": errors,
    })
}
