//! Workspace browsing helpers: path containment, file tree, file preview and
//! unified diff construction.

use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};
use walkdir::WalkDir;

const IGNORED: &[&str] = &[
    ".git", ".rcode", "target", "node_modules", ".idea", ".vscode", "dist", "build", "__pycache__",
];
const MAX_ENTRIES: usize = 600;
const MAX_FILE_BYTES: u64 = 512 * 1024;

/// Resolve a workspace-relative path. Absolute paths and `..` are rejected for
/// the Web-facing file APIs (agent tools still run under their own `cwd`).
pub fn safe_join(workspace: &Path, rel: &str) -> Result<PathBuf> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Ok(workspace.to_path_buf());
    }
    let candidate = Path::new(trimmed);
    if candidate.is_absolute() {
        bail!("absolute paths are not allowed");
    }
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        bail!("parent traversal is not allowed");
    }
    let joined = workspace.join(candidate);
    if let Ok(canon) = joined.canonicalize() {
        if let Ok(root) = workspace.canonicalize() {
            if !canon.starts_with(&root) {
                bail!("path escapes the workspace");
            }
        }
    }
    Ok(joined)
}

/// Flat, depth-annotated listing; the client renders indentation from `depth`.
pub fn tree(workspace: &Path, rel: Option<&str>) -> Result<Value> {
    let base = safe_join(workspace, rel.unwrap_or(""))?;
    if !base.is_dir() {
        bail!("not a directory: {}", base.display());
    }
    let mut items = Vec::new();
    for entry in WalkDir::new(&base)
        .max_depth(3)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !IGNORED.contains(&name.as_ref())
        })
        .filter_map(|entry| entry.ok())
    {
        if items.len() >= MAX_ENTRIES {
            break;
        }
        let path = entry.path();
        if path == base {
            continue;
        }
        let Ok(stripped) = path.strip_prefix(workspace) else {
            continue;
        };
        let rel_path = stripped.to_string_lossy().replace('\\', "/");
        let depth = entry.depth().saturating_sub(1);
        items.push(json!({
            "name": entry.file_name().to_string_lossy(),
            "path": rel_path,
            "depth": depth,
            "dir": entry.file_type().is_dir(),
        }));
    }
    items.sort_by(|a, b| {
        let pa = a["path"].as_str().unwrap_or("").to_lowercase();
        let pb = b["path"].as_str().unwrap_or("").to_lowercase();
        pa.cmp(&pb)
    });
    Ok(json!({ "root": workspace.to_string_lossy(), "items": items }))
}

pub fn read_file(workspace: &Path, rel: &str) -> Result<Value> {
    let path = safe_join(workspace, rel)?;
    let meta = std::fs::metadata(&path)?;
    if meta.len() > MAX_FILE_BYTES {
        bail!("file too large to preview ({} bytes)", meta.len());
    }
    if !meta.is_file() {
        bail!("not a file");
    }
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| String::from("<binary or non-UTF8 file>"));
    Ok(json!({
        "path": rel.replace('\\', "/"),
        "content": content,
        "size": meta.len(),
        "ext": path.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default(),
    }))
}

/// Structured unified diff; `lines` carries one row per change so the browser
/// can colour it without parsing text.
pub fn diff_payload(rel: &str, before: &str, after: &str) -> Value {
    let diff = TextDiff::from_lines(before, after);
    let mut lines = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    for change in diff.iter_all_changes() {
        let (tag, label) = match change.tag() {
            ChangeTag::Delete => {
                removed += 1;
                ("del", "-")
            }
            ChangeTag::Insert => {
                added += 1;
                ("add", "+")
            }
            ChangeTag::Equal => ("ctx", " "),
        };
        let text = change.value().trim_end_matches(['\n', '\r']).to_string();
        lines.push(json!({ "type": tag, "marker": label, "text": text }));
    }
    json!({
        "path": rel.replace('\\', "/"),
        "before": before,
        "after": after,
        "lines": lines,
        "added": added,
        "removed": removed,
    })
}
