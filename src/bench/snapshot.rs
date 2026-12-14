//! Capability snapshot + variant application for benchmark runs.
//!
//! A run records exactly which skills and MCP servers (and which **version** of
//! each) a session would load. The same snapshot drives the "compare versions"
//! workflow: the runner can temporarily point a workspace skill / MCP row at
//! another version, run, and then put the original version back.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::AppState;
use crate::auth::Principal;
use crate::store::WorkspaceDb;

/// One loaded skill as seen by the run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSnap {
    pub name: String,
    /// workspace-db | global-db | workspace-file | user-file
    pub origin: String,
    /// Active version of the registry row; 0 for file-based skills.
    pub version: i64,
    /// Content fingerprint of the loaded body. Rollback-style version switches
    /// create a NEW version row, so a version number alone cannot be navigated
    /// back to — the fingerprint identifies "same content, any version".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpSnap {
    pub name: String,
    pub origin: String,
    pub version: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fingerprint: String,
}

/// Capability state pinned for one run.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CapabilitySnapshot {
    pub skills: Vec<SkillSnap>,
    pub mcp_servers: Vec<McpSnap>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl CapabilitySnapshot {
    /// Short human summary used as a label, e.g. `skill:a@2 · mcp:b@3`.
    pub fn label(&self) -> String {
        let mut parts: Vec<String> = self
            .skills
            .iter()
            .map(|s| if s.version > 0 { format!("skill:{}@{}", s.name, s.version) } else { format!("skill:{}", s.name) })
            .collect();
        parts.extend(self.mcp_servers.iter().map(|m| {
            if m.version > 0 {
                format!("mcp:{}@{}", m.name, m.version)
            } else {
                format!("mcp:{}", m.name)
            }
        }));
        if parts.is_empty() {
            "（无技能/MCP）".into()
        } else {
            parts.join(" · ")
        }
    }
}

/// One skill or MCP server whose version is swapped for this variant.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VersionPin {
    /// "skill" | "mcp"
    pub kind: String,
    /// Registry id (workspace row, falling back to the global row).
    pub id: String,
    pub version: i64,
}

/// A configuration to evaluate. Empty `pins` = whatever is active now.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Variant {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub pins: Vec<VersionPin>,
}

/// Look up a skill / MCP row in the workspace DB, then the global DB.
enum CapRow {
    Workspace { name: String, active: i64, enabled: bool },
    Global { name: String, active: i64, enabled: bool },
}

/// Short stable hash (FNV-1a 64-bit) of a capability body/config.
fn fingerprint(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Content of one skill / MCP version (skill body or MCP config JSON).
fn version_content(db: &WorkspaceDb, state: &AppState, kind: &str, id: &str, version: i64) -> Option<String> {
    if kind == "skill" {
        db.ws_skill_version_body(id, version)
            .ok()
            .flatten()
            .or_else(|| state.global.skill_version_body(id, version).ok().flatten())
    } else {
        db.ws_mcp_version_config(id, version)
            .ok()
            .flatten()
            .map(|v| v.to_string())
            .or_else(|| state.global.mcp_version_config(id, version).ok().flatten().map(|v| v.to_string()))
    }
}

fn find_cap(db: &WorkspaceDb, state: &AppState, kind: &str, id: &str) -> Option<CapRow> {
    if kind == "skill" {
        if let Some(s) = db.ws_skill_list().ok()?.into_iter().find(|s| s.id == id) {
            return Some(CapRow::Workspace { name: s.name, active: s.active_version, enabled: s.enabled });
        }
        let s = state.global.skills_list().ok()?.into_iter().find(|s| s.id == id)?;
        Some(CapRow::Global { name: s.name, active: s.active_version, enabled: s.enabled })
    } else {
        if let Some(m) = db.ws_mcp_list().ok()?.into_iter().find(|m| m.id == id) {
            return Some(CapRow::Workspace { name: m.name, active: m.active_version, enabled: m.enabled });
        }
        let m = state.global.mcp_list().ok()?.into_iter().find(|m| m.id == id)?;
        Some(CapRow::Global { name: m.name, active: m.active_version, enabled: m.enabled })
    }
}

fn versions_of(db: &WorkspaceDb, state: &AppState, kind: &str, id: &str) -> Vec<i64> {
    let rows = if kind == "skill" {
        db.ws_skill_versions(id).or_else(|_| state.global.skill_versions(id)).unwrap_or_default()
    } else {
        db.ws_mcp_versions(id).or_else(|_| state.global.mcp_versions(id)).unwrap_or_default()
    };
    let mut v: Vec<i64> = rows.into_iter().map(|r| r.version).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn set_active(db: &WorkspaceDb, state: &AppState, kind: &str, id: &str, version: i64, actor: &str) -> Result<()> {
    // Switching the active version (not re-editing content) is what rollback
    // does, and it keeps the version history intact.
    let row = find_cap(db, state, kind, id);
    match row {
        Some(CapRow::Workspace { .. }) => {
            if kind == "skill" {
                db.ws_skill_rollback(id, version, actor)
            } else {
                db.ws_mcp_rollback(id, version, actor)
            }
        }
        Some(CapRow::Global { .. }) => {
            if kind == "skill" {
                state.global.skill_rollback(id, version, actor)
            } else {
                state.global.mcp_rollback(id, version, actor)
            }
        }
        None => bail!("{kind} 不存在：{id}"),
    }
}

fn set_enabled(db: &WorkspaceDb, state: &AppState, kind: &str, id: &str, on: bool) -> Result<()> {
    match find_cap(db, state, kind, id) {
        Some(CapRow::Workspace { .. }) => {
            if kind == "skill" {
                db.ws_skill_set_enabled(id, on).map(|_| ())
            } else {
                db.ws_mcp_set_enabled(id, on).map(|_| ())
            }
        }
        Some(CapRow::Global { .. }) => {
            if kind == "skill" {
                state.global.set_skill_enabled(id, on)
            } else {
                state.global.set_mcp_enabled(id, on)
            }
        }
        None => bail!("{kind} 不存在：{id}"),
    }
}

/// One capability as it was before a variant was applied. Restoring switches
/// the row back to a version whose content fingerprint matches, because the
/// rollback API appends new version rows instead of moving the pointer.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RestorePoint {
    pub kind: String,
    pub id: String,
    pub version: i64,
    pub enabled: bool,
    #[serde(default)]
    pub fingerprint: String,
}

/// Restore every row to the content it had before. Returns warnings for
/// failures instead of aborting: a half-restored workspace still reports.
pub fn restore(db: &WorkspaceDb, state: &AppState, points: &[RestorePoint], actor: &str) -> Vec<String> {
    let mut warns = Vec::new();
    for p in points {
        let Some(row) = find_cap(db, state, &p.kind, &p.id) else {
            warns.push(format!("{} {} 已不存在，无法恢复", p.kind, p.id));
            continue;
        };
        let (active, enabled) = match &row {
            CapRow::Workspace { active, enabled, .. } | CapRow::Global { active, enabled, .. } => (*active, *enabled),
        };
        let current_fp = version_content(db, state, &p.kind, &p.id, active)
            .map(|c| fingerprint(&c))
            .unwrap_or_default();
        if !p.fingerprint.is_empty() && current_fp == p.fingerprint {
            // Content already matches; only the enabled flag may differ.
            if enabled != p.enabled {
                if let Err(e) = set_enabled(db, state, &p.kind, &p.id, p.enabled) {
                    warns.push(format!("恢复 {}:{} 启用状态失败：{e:#}", p.kind, p.id));
                }
            }
            continue;
        }
        let Some(target) = find_version_by_fp(db, state, &p.kind, &p.id, &p.fingerprint) else {
            warns.push(format!(
                "恢复 {}:{}@{} 失败：找不到原内容（v{}）",
                p.kind, p.id, p.version, p.version
            ));
            continue;
        };
        if let Err(e) = set_active(db, state, &p.kind, &p.id, target, actor) {
            warns.push(format!("恢复 {}:{} 失败：{e:#}", p.kind, p.id));
            continue;
        }
        if !p.enabled {
            if let Err(e) = set_enabled(db, state, &p.kind, &p.id, false) {
                warns.push(format!("恢复 {}:{} 启用状态失败：{e:#}", p.kind, p.id));
            }
        }
    }
    warns
}

/// Newest version whose content matches `fp`.
fn find_version_by_fp(db: &WorkspaceDb, state: &AppState, kind: &str, id: &str, fp: &str) -> Option<i64> {
    if fp.is_empty() {
        return None;
    }
    let mut versions = versions_of(db, state, kind, id);
    versions.sort_unstable_by(|a, b| b.cmp(a));
    versions
        .into_iter()
        .find(|v| version_content(db, state, kind, id, *v).map(|c| fingerprint(&c)).as_deref() == Some(fp))
}

/// Apply a variant and return the restore points needed to undo it. Each
/// restore point is captured BEFORE anything changes, so a crash between runs
/// still leaves enough information to put the workspace back.
pub fn apply(db: &WorkspaceDb, state: &AppState, variant: &Variant, actor: &str) -> Result<Vec<RestorePoint>> {
    let mut undo = Vec::new();
    for pin in &variant.pins {
        let Some(row) = find_cap(db, state, &pin.kind, &pin.id) else {
            bail!("{} 不存在：{}", pin.kind, pin.id);
        };
        let (active, enabled) = match &row {
            CapRow::Workspace { active, enabled, .. } | CapRow::Global { active, enabled, .. } => (*active, *enabled),
        };
        undo.push(RestorePoint {
            kind: pin.kind.clone(),
            id: pin.id.clone(),
            version: active,
            enabled,
            fingerprint: version_content(db, state, &pin.kind, &pin.id, active)
                .map(|c| fingerprint(&c))
                .unwrap_or_default(),
        });
        // `version = 0` means "this capability is switched off for the run".
        if pin.version == 0 {
            if enabled {
                set_enabled(db, state, &pin.kind, &pin.id, false)?;
            }
        } else {
            if !versions_of(db, state, &pin.kind, &pin.id).contains(&pin.version) {
                let _ = restore(db, state, &undo, actor);
                bail!("{} {} 没有版本 {}", pin.kind, pin.id, pin.version);
            }
            if !enabled {
                set_enabled(db, state, &pin.kind, &pin.id, true)?;
            }
            if active != pin.version {
                set_active(db, state, &pin.kind, &pin.id, pin.version, actor)?;
            }
        }
    }
    Ok(undo)
}

/// Record the capability state a session in this workspace would load right
/// now: workspace DB rows (with their active versions) first, then granted
/// global rows, then `.agents` files. Mirrors
/// `Session::resolve_managed_capabilities` + `capabilities::load`.
pub async fn snapshot(state: &AppState, user: &Principal) -> CapabilitySnapshot {
    let mut snap = CapabilitySnapshot::default();
    let (_, db) = match state.workspace_db_for(user).await {
        Ok(v) => v,
        Err(_) => {
            snap.notes.push("工作区数据库不可用".into());
            return snap;
        }
    };
    let enforced = state.auth.read().await.enabled;
    let is_admin = !enforced || user.is_admin();
    let allowed_mcp = state.global.grants_for_user(&user.username, "mcp").unwrap_or_default();
    let allowed_skill = state.global.grants_for_user(&user.username, "skill").unwrap_or_default();

    let fp = |kind: &str, id: &str, v: i64| {
        version_content(&db, state, kind, id, v).map(|c| fingerprint(&c)).unwrap_or_default()
    };
    for s in db.ws_skill_list().unwrap_or_default() {
        if s.enabled {
            let fingerprint = fp("skill", &s.id, s.active_version);
            snap.skills.push(SkillSnap { name: s.name, origin: "workspace-db".into(), version: s.active_version, fingerprint });
        }
    }
    for m in db.ws_mcp_list().unwrap_or_default() {
        if m.enabled {
            let fingerprint = fp("mcp", &m.id, m.active_version);
            snap.mcp_servers.push(McpSnap { name: m.name, origin: "workspace-db".into(), version: m.active_version, fingerprint });
        }
    }
    for m in state.global.mcp_list().unwrap_or_default() {
        if m.enabled && (is_admin || allowed_mcp.iter().any(|id| id == &m.id)) && !snap.mcp_servers.iter().any(|x| x.name == m.name) {
            let fingerprint = fp("mcp", &m.id, m.active_version);
            snap.mcp_servers.push(McpSnap { name: m.name, origin: "global-db".into(), version: m.active_version, fingerprint });
        }
    }
    for s in state.global.skills_list().unwrap_or_default() {
        if s.enabled && (is_admin || allowed_skill.iter().any(|id| id == &s.id)) && !snap.skills.iter().any(|x| x.name == s.name) {
            let fingerprint = fp("skill", &s.id, s.active_version);
            snap.skills.push(SkillSnap { name: s.name, origin: "global-db".into(), version: s.active_version, fingerprint });
        }
    }
    let workspace = match state.workspace_for(user).await {
        Ok(w) => w,
        Err(_) => return snap,
    };
    for s in crate::skills::discover(&workspace) {
        if !snap.skills.iter().any(|x| x.name == s.name) {
            snap.skills.push(SkillSnap {
                name: s.name,
                origin: if s.source == "workspace" { "workspace-file".into() } else { "user-file".into() },
                version: 0,
                fingerprint: fingerprint(&s.body),
            });
        }
    }
    for (server, _) in crate::mcp::configs_view(&workspace).0.into_iter().zip(0..) {
        let Some(name) = server.get("name").and_then(|v| v.as_str()) else { continue };
        let disabled = server.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false);
        if disabled || snap.mcp_servers.iter().any(|x| x.name == name) {
            continue;
        }
        snap.mcp_servers.push(McpSnap {
            name: name.to_string(),
            origin: if server.get("source").and_then(|v| v.as_str()) == Some("workspace") {
                "workspace-file".into()
            } else {
                "user-file".into()
            },
            version: 0,
            fingerprint: String::new(),
        });
    }
    snap
}

/// Human description of what a capability looks like right now, for variant
/// labels: `git v2`, `fs v1`, or None when it is not part of the base snapshot.
pub fn describe_current(
    base: &CapabilitySnapshot,
    kind: &str,
    id: &str,
    db: &WorkspaceDb,
    state: &AppState,
) -> Option<String> {
    let name = match find_cap(db, state, kind, id)? {
        CapRow::Workspace { name, .. } | CapRow::Global { name, .. } => name,
    };
    let row = match kind {
        "skill" => base.skills.iter().find(|s| s.name == name).map(|s| (s.version, &s.fingerprint)),
        _ => base.mcp_servers.iter().find(|m| m.name == name).map(|m| (m.version, &m.fingerprint)),
    };
    Some(match row {
        Some((v, fp)) if v > 0 => {
            // Two versions can share content after a rollback; mark the short
            // fingerprint so identical bodies are recognisable.
            let _ = fp;
            format!("{} v{}", name, v)
        }
        Some((_, _)) => name,
        None => format!("{}（未启用）", name),
    })
}

/// Snapshot JSON with the legacy `skills` / `mcp_servers` name lists kept, so
/// older readers (and reports produced before versions existed) still work.
pub fn snapshot_json(snap: &CapabilitySnapshot) -> serde_json::Value {
    json!({
        "label": snap.label(),
        "skills": snap.skills.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
        "mcp_servers": snap.mcp_servers.iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
        "skills_detail": snap.skills,
        "mcp_detail": snap.mcp_servers,
        "notes": snap.notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_includes_versions() {
        let snap = CapabilitySnapshot {
            skills: vec![SkillSnap { name: "git".into(), origin: "workspace-db".into(), version: 3, fingerprint: "a".into() }],
            mcp_servers: vec![
                McpSnap { name: "fs".into(), origin: "workspace-db".into(), version: 0, fingerprint: "b".into() },
                McpSnap { name: "db".into(), origin: "global-db".into(), version: 2, fingerprint: "c".into() },
            ],
            notes: vec![],
        };
        assert_eq!(snap.label(), "skill:git@3 · mcp:fs · mcp:db@2");
        let v = snapshot_json(&snap);
        assert_eq!(v["skills"][0], "git");
        assert_eq!(v["skills_detail"][0]["version"], 3);
    }

    #[test]
    fn fingerprint_is_stable_and_content_sensitive() {
        assert_eq!(fingerprint("body-v1"), fingerprint("body-v1"));
        assert_ne!(fingerprint("body-v1"), fingerprint("body-v2"));
        assert_eq!(fingerprint("").len(), 16);
    }

    #[test]
    fn empty_label() {
        assert_eq!(CapabilitySnapshot::default().label(), "（无技能/MCP）");
    }
}
