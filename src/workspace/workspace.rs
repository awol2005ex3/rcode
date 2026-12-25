//! Workspace browsing helpers: path containment, file tree, file preview and
//! unified diff construction, plus the browser-driven file-management mutations
//! (download / chunked upload / mkdir / delete).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use std::ffi::OsString;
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
    let trimmed_str: &str = trimmed.as_ref();
    let candidate = Path::new(trimmed_str);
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

/// The agent's system prompt and tool docs refer to the workspace root as
/// `/workspace/...` (the container convention models are trained on). On a
/// native host that path doesn't exist — it's the model's name for *our*
/// workspace — so a leading `/workspace/` must resolve to the workspace root
/// rather than being treated as a host absolute path. Without this shim the
/// path gets joined under the workspace (`<root>/workspace/app`) and then
/// rejected as out-of-workspace on Windows (where `Path::is_absolute` is false
/// for a leading `/`), or fails on Linux. Strips exactly one leading
/// `/workspace` segment; deeper occurrences are left untouched.
fn strip_workspace_prefix(raw: &str) -> std::borrow::Cow<'_, str> {
    let norm = raw.replace('\\', "/");
    if let Some(rest) = norm.strip_prefix("/workspace/") {
        return std::borrow::Cow::Owned(rest.to_string());
    }
    if norm == "/workspace" {
        return std::borrow::Cow::Owned(String::new());
    }
    std::borrow::Cow::Borrowed(raw.trim())
}

/// Resolve an agent file-tool path and guarantee it stays inside `workspace`.
///
/// Unlike the Web-facing `safe_join`, agent tools legitimately accept absolute
/// paths and `..` from the model, so we cannot reject those outright. Instead
/// we resolve them the same way rpi does (relative → cwd = workspace) and then
/// verify containment after canonicalization, which also collapses symlinks.
/// This is a defence-in-depth layer on top of the kernel sandbox: it stops the
/// model from *asking* to read `~/.rcode/config.sqlite` or `../other-user/...`
/// directly through a file tool, and produces a clear error instead.
pub fn resolve_agent_path(workspace: &Path, raw: &str) -> Result<PathBuf> {
    // Fold the model's `/workspace/...` alias onto the real workspace root
    // before absolute-path detection, so the convention resolves correctly on
    // native hosts where no such directory exists.
    let trimmed = strip_workspace_prefix(raw);
    if trimmed.is_empty() {
        return Ok(workspace.to_path_buf());
    }
    let trimmed_str: &str = trimmed.as_ref();
    let candidate = Path::new(trimmed_str);
    // Resolve relative paths against the workspace, which is the tools' cwd.
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    };

    // Canonicalize the deepest existing ancestor so the check also works for
    // paths that don't exist yet (e.g. a `write` target), then re-append the
    // remaining components. canonicalize() resolves symlinks and `..`.
    let (base, tail): (PathBuf, Vec<OsString>) = deepest_existing_ancestor(&joined);
    let canon_base = base
        .canonicalize()
        .map_err(|e| anyhow!("路径不可解析: {} ({e})", base.display()))?;
    let root = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());

    if !canon_base.starts_with(&root) {
        bail!("路径超出工作区: {}", raw);
    }

    let mut resolved = canon_base;
    for part in tail {
        // Reject a symlink that appears only in the not-yet-existing tail by
        // re-checking each progressively longer path.
        resolved.push(part);
        if resolved.exists() {
            let canon = resolved.canonicalize().unwrap_or_else(|_| resolved.clone());
            if !canon.starts_with(&root) {
                bail!("路径超出工作区（符号链接逃逸）: {}", trimmed);
            }
            resolved = canon;
        }
    }
    Ok(resolved)
}

/// Split `path` into its deepest existing ancestor and the remaining components.
fn deepest_existing_ancestor(path: &Path) -> (PathBuf, Vec<OsString>) {
    let mut cur = path.to_path_buf();
    let mut tail: Vec<OsString> = Vec::new();
    while !cur.exists() {
        match cur.file_name() {
            Some(name) => tail.push(name.to_os_string()),
            None => break,
        }
        match cur.parent() {
            Some(parent) => cur = parent.to_path_buf(),
            None => break,
        }
    }
    tail.reverse();
    (cur, tail)
}

/// One-level listing of `rel` (defaults to the workspace root). The Web UI
/// expands directories on demand, so both panes start collapsed and deep trees
/// never hit the entry cap or the old 3-level walk limit.
pub fn tree(workspace: &Path, rel: Option<&str>) -> Result<Value> {
    let rel = rel.unwrap_or("").trim();
    let base = safe_join(workspace, rel)?;
    if !base.is_dir() {
        bail!("not a directory: {}", base.display());
    }
    // `depth` is workspace-relative, not relative to `base`, so an expanded
    // child can be indented consistently no matter which request returned it.
    let child_depth = rel
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .count();
    let mut items = Vec::new();
    for entry in WalkDir::new(&base)
        .min_depth(1)
        .max_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            !IGNORED.contains(&name.as_ref())
        })
        .filter_map(|entry| entry.ok())
    {
        if items.len() >= MAX_ENTRIES {
            break;
        }
        let path = entry.path();
        let Ok(stripped) = path.strip_prefix(workspace) else {
            continue;
        };
        let rel_path = stripped.to_string_lossy().replace('\\', "/");
        items.push(json!({
            "name": entry.file_name().to_string_lossy(),
            "path": rel_path,
            "depth": child_depth,
            "dir": entry.file_type().is_dir(),
        }));
    }
    items.sort_by(|a, b| {
        let dir_a = a["dir"].as_bool().unwrap_or(false);
        let dir_b = b["dir"].as_bool().unwrap_or(false);
        dir_b.cmp(&dir_a).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
        })
    });
    Ok(json!({ "root": workspace.to_string_lossy(), "path": rel, "items": items }))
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

/// Search workspace files by name or content.
///
/// The workspace tree is lazy (one level per request), so this walks the
/// whole tree once via WalkDir, skipping the ignored directories and
/// binary / oversized files (a text-file preview is capped at MAX_FILE_BYTES
/// by `read_file`; searching content only for readable text files).
pub fn search(workspace: &Path, q: &str, mode: &str) -> Result<Value> {
    let needle = q.trim().to_lowercase();
    let mut hits: Vec<Value> = Vec::new();
    for entry in WalkDir::new(workspace)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            !IGNORED.contains(&name.as_ref())
        })
        .filter_map(|entry| entry.ok())
    {
        if hits.len() >= MAX_ENTRIES {
            break;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        // Rel path, workspace-relative, forward slashes.
        let Ok(rel_str) = path.strip_prefix(workspace) else {
            continue;
        };
        let rel = rel_str.to_string_lossy().replace('\\', "/");
        // Name match (mode "name" or "content").
        let name_matches = rel.to_lowercase().contains(&needle);
        if !name_matches && mode == "name" {
            continue;
        }
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        // Content match (mode "content") on readable text files only.
        if mode == "content" && !name_matches {
            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(_) => continue, // binary or non-UTF8
            };
            if !content.to_lowercase().contains(&needle) {
                continue;
            }
            hits.push(json!({
                "path": rel,
                "name": path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                "match": "content",
            }));
            continue;
        }
        hits.push(json!({
            "path": rel,
            "name": path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
            "match": if name_matches { "name" } else { "content" },
        }));
    }
    hits.sort_by(|a, b| {
        let pa = a["path"].as_str().unwrap_or("");
        let pb = b["path"].as_str().unwrap_or("");
        pa.cmp(pb)
    });
    Ok(json!({ "root": workspace.to_string_lossy(), "items": hits }))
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

// ---------------------------------------------------------------------------
// workspace mutations (browser-driven file management)
// ---------------------------------------------------------------------------

/// Stream a workspace file to the caller for download. Returns the raw bytes
/// plus a best-effort content type and an ASCII-safe file name, so the HTTP
/// layer can build `Content-Disposition` without re-reading the file.
pub fn download_file(workspace: &Path, rel: &str) -> Result<(Vec<u8>, String, String)> {
    let path = safe_join(workspace, rel)?;
    let meta = std::fs::metadata(&path)?;
    if !meta.is_file() {
        bail!("not a file: {}", path.display());
    }
    if meta.len() > MAX_FILE_BYTES {
        bail!("file too large to download ({} bytes)", meta.len());
    }
    let bytes = std::fs::read(&path)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".into());
    let mime = mime_for(&name);
    Ok((bytes, mime, name))
}

/// Create a directory (and any missing parents) at `rel`.
pub fn create_dir(workspace: &Path, rel: &str) -> Result<Value> {
    let trimmed = rel.trim().trim_matches('/');
    if trimmed.is_empty() {
        bail!("目录名不能为空");
    }
    let path = safe_join(workspace, trimmed)?;
    if path.exists() {
        bail!("路径已存在：{}", trimmed);
    }
    std::fs::create_dir_all(&path)?;
    Ok(json!({ "path": trimmed.replace('\\', "/") }))
}

/// Delete a file or a directory. Directories are removed recursively — this is
/// the browser's explicit destructive action, gated by a confirm dialog.
/// Silently succeeds on a missing path so a stale UI click stays idempotent.
pub fn delete_path(workspace: &Path, rel: &str) -> Result<Value> {
    let trimmed = rel.trim().trim_matches('/');
    if trimmed.is_empty() {
        bail!("不能删除工作区根目录");
    }
    let path = safe_join(workspace, trimmed)?;
    if !path.exists() {
        return Ok(json!({ "path": trimmed.replace('\\', "/"), "deleted": false }));
    }
    let was_dir = path.is_dir();
    let result = if was_dir {
        std::fs::remove_dir_all(&path)
    } else {
        std::fs::remove_file(&path)
    };
    result?;
    Ok(json!({
        "path": trimmed.replace('\\', "/"),
        "deleted": true,
        "dir": was_dir,
    }))
}

// ---------------------------------------------------------------------------
// chunked upload
// ---------------------------------------------------------------------------
// A large file would blow the request body limit and pin memory if sent in one
// shot. Mirrors http_file_server_rs: `init` opens a single temp file, `chunk`
// appends to it in order, `complete` atomically renames it into the workspace.
// No chunk directories, no merge phase, no whole-file `Bytes` accumulation.

/// Default chunk size the client should use (2 MiB).
pub const UPLOAD_CHUNK_BYTES: usize = 2 * 1024 * 1024;

/// Single in-flight upload. Chunks arrive in order, so appending to one temp
/// file is enough; `received` tracks completeness for the final validation.
pub struct UploadSession {
    pub tmp_path: PathBuf,
    pub dest_rel: String,
    pub total_chunks: usize,
    pub received: Vec<bool>,
    pub overwrite: bool,
    pub created_at_ms: i64,
}

/// Stale sessions (browser closed mid-upload) would leak temp files forever.
/// Sweep anything older than 24h on each `init`.
fn sweep_stale(sessions: &mut HashMap<String, UploadSession>) {
    let cutoff = crate::protocol::now_ms() - 24 * 60 * 60 * 1000;
    let stale: Vec<String> = sessions
        .iter()
        .filter(|(_, s)| s.created_at_ms < cutoff)
        .map(|(id, _)| id.clone())
        .collect();
    for id in stale {
        if let Some(s) = sessions.remove(&id) {
            let _ = std::fs::remove_file(&s.tmp_path);
        }
    }
}

/// Begin a chunked upload. Returns an `upload_id` the client sends back on every
/// chunk and on completion. The temp file lives outside the workspace so a
/// half-uploaded blob is never visible in the file tree.
pub fn upload_init(
    workspace: &Path,
    tmp_dir: &Path,
    rel: &str,
    total_chunks: usize,
    overwrite: bool,
    sessions: &mut HashMap<String, UploadSession>,
) -> Result<Value> {
    let trimmed = rel.trim().trim_matches('/');
    if trimmed.is_empty() {
        bail!("上传路径不能为空");
    }
    if total_chunks == 0 || total_chunks > 100_000 {
        bail!("total_chunks 越界");
    }
    // Surface "parent missing" / "target is a dir" now, not after all chunks land.
    let dest = safe_join(workspace, trimmed)?;
    if let Some(parent) = dest.parent() {
        if !parent.exists() {
            bail!("目标目录不存在：{}", trimmed);
        }
    }
    if dest.exists() && !dest.is_file() {
        bail!("目标路径不是文件：{}", trimmed);
    }

    sweep_stale(sessions);
    let upload_id = uuid::Uuid::new_v4().simple().to_string();
    std::fs::create_dir_all(tmp_dir)?;
    let tmp_path = tmp_dir.join(&upload_id);
    std::fs::write(&tmp_path, b"")?;
    sessions.insert(
        upload_id.clone(),
        UploadSession {
            tmp_path,
            dest_rel: trimmed.replace('\\', "/"),
            total_chunks,
            received: vec![false; total_chunks],
            overwrite,
            created_at_ms: crate::protocol::now_ms(),
        },
    );
    Ok(json!({
        "upload_id": upload_id,
        "chunk_size": UPLOAD_CHUNK_BYTES,
    }))
}

/// Append one chunk to the temp file. Chunks arrive in order (the client sends
/// them sequentially), so each is written with plain append semantics.
pub fn upload_chunk(
    sessions: &mut HashMap<String, UploadSession>,
    upload_id: &str,
    index: usize,
    bytes: &[u8],
) -> Result<()> {
    let tmp_path = {
        let session = sessions
            .get(upload_id)
            .ok_or_else(|| anyhow::anyhow!("上传会话不存在或已过期"))?;
        if index >= session.total_chunks {
            bail!("chunk_index 越界");
        }
        session.tmp_path.clone()
    };
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&tmp_path)?;
    file.write_all(bytes)?;
    file.flush()?;
    // Mark only after the bytes are durably on disk.
    if let Some(session) = sessions.get_mut(upload_id) {
        session.received[index] = true;
    }
    Ok(())
}

/// Finish a chunked upload: verify every chunk arrived, then atomically rename
/// the temp file to its final workspace path. Falls back to copy+delete if the
/// rename crosses a device boundary.
pub fn upload_complete(
    workspace: &Path,
    sessions: &mut HashMap<String, UploadSession>,
    upload_id: &str,
) -> Result<Value> {
    let (tmp_path, dest_rel, overwrite) = {
        let session = sessions
            .get(upload_id)
            .ok_or_else(|| anyhow::anyhow!("上传会话不存在或已过期"))?;
        let missing: Vec<usize> = session
            .received
            .iter()
            .enumerate()
            .filter(|(_, r)| !**r)
            .map(|(i, _)| i)
            .collect();
        if !missing.is_empty() {
            bail!("缺少分片：{:?}", missing);
        }
        (session.tmp_path.clone(), session.dest_rel.clone(), session.overwrite)
    };
    let dest = safe_join(workspace, &dest_rel)?;
    if dest.exists() && !overwrite {
        bail!("已存在同名文件：{}", dest_rel);
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Err(_err) = std::fs::rename(&tmp_path, &dest) {
        // Cross-device rename fails; fall back to copy+delete.
        std::fs::copy(&tmp_path, &dest)?;
        let _ = std::fs::remove_file(&tmp_path);
    }
    let size = std::fs::metadata(&dest)?.len();
    sessions.remove(upload_id);
    Ok(json!({
        "path": dest_rel,
        "size": size,
        "overwritten": true,
    }))
}

/// Drop a session and its temp file — the client aborts a failed upload.
pub fn upload_abort(sessions: &mut HashMap<String, UploadSession>, upload_id: &str) {
    if let Some(s) = sessions.remove(upload_id) {
        let _ = std::fs::remove_file(&s.tmp_path);
    }
}

/// Best-effort content type for a downloaded file name.
fn mime_for(name: &str) -> String {
    let ext = name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" | "toml" | "json" | "js" | "ts" | "md" | "txt" | "py" | "kt" | "java" | "c" | "cpp"
        | "h" | "go" | "yaml" | "yml" | "html" | "css" | "sh" | "lock" => "text/plain; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
    .to_string()
}
