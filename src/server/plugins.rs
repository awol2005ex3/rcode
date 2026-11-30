//! Frontend plugins: data-only bundles of JS / CSS that re-render the output
//! of a tool call in the Web UI.
//!
//! A plugin is a directory under `<OS user dir>/.rcode/plugins/` (or a directory
//! passed with `--plugins-dir` at startup) containing a `plugin.yaml`:
//!
//! ```yaml
//! name: plugin-test1        # unique plugin name
//! type: tool-call-render    # plugin kind (only this kind is supported today)
//! tools:                    # which tool names this plugin renders; empty = all
//!   - bash
//! src:                      # relative asset paths inside this directory
//!   - src/js/plugin.js
//!   - src/css/style.css
//! ```
//!
//! This is explicitly *not* a native/plugin-ABI system: no code is loaded into
//! the Rust process. The manifest only decides which JS/CSS files the browser
//! fetches; the JS registers a renderer through `RcodePlugins.register()`.
//! Missing / malformed directories are skipped with a warning, never fatal.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::workspace::safe_join;

const MAX_PLUGINS: usize = 64;
const MAX_ASSETS_PER_PLUGIN: usize = 40;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_ASSET_BYTES: u64 = 8 * 1024 * 1024;

/// One CSS/JS (or other static) file declared by a plugin.
#[derive(Debug, Clone)]
pub struct PluginAsset {
    /// Path relative to the plugin directory, normalized to forward slashes.
    pub rel: String,
    /// "js" | "css" | "other" — used by the browser loader.
    pub kind: &'static str,
    /// Absolute path on disk, already validated to stay inside the plugin dir.
    pub file: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Plugin {
    pub name: String,
    /// Plugin kind, e.g. `tool-call-render`.
    pub kind: String,
    /// Tool names this plugin renders; empty means "all tools".
    pub tools: Vec<String>,
    pub dir: PathBuf,
    pub assets: Vec<PluginAsset>,
    /// Content hash of all assets, used as a cache-buster query param.
    pub version: String,
}

impl Plugin {
    pub fn view(&self) -> Value {
        json!({
            "name": self.name,
            "type": self.kind,
            "tools": self.tools,
            "version": self.version,
            "dir": self.dir.to_string_lossy(),
            "assets": self.assets.iter().map(|a| json!({
                "path": a.rel,
                "kind": a.kind,
                "url": format!(
                    "/api/plugins/asset?name={}&path={}&v={}",
                    url_encode(&self.name),
                    url_encode(&a.rel),
                    self.version
                ),
            })).collect::<Vec<_>>(),
        })
    }
}

/// Root directories, in precedence order (later entries override earlier ones
/// when two plugins share a name). The default user directory comes first so a
/// CLI-specified directory can override a bundled plugin during development.
pub fn roots() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        out.push(home.join(".rcode").join("plugins"));
    }
    // Manual arg parsing keeps startup dependency-free; unknown args are ignored
    // (the sandbox helper subcommand is consumed before this is ever called).
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--plugins-dir" {
            if i + 1 < args.len() {
                out.push(PathBuf::from(&args[i + 1]));
                i += 2;
                continue;
            }
        } else if let Some(value) = arg.strip_prefix("--plugins-dir=") {
            if !value.is_empty() {
                out.push(PathBuf::from(value));
            }
        }
        i += 1;
    }
    let mut seen = std::collections::BTreeSet::new();
    out.retain(|p| seen.insert(p.to_string_lossy().into_owned()));
    out
}

/// Discovery result: plugins ready for the browser plus human-readable problems.
pub struct Discovered {
    pub plugins: Vec<Plugin>,
    pub roots: Vec<PathBuf>,
    pub errors: Vec<String>,
}

impl Discovered {
    pub fn view(&self) -> Value {
        json!({
            "plugins": self.plugins.iter().map(Plugin::view).collect::<Vec<_>>(),
            "roots": self.roots.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
            "errors": self.errors,
        })
    }

    pub fn find(&self, name: &str) -> Option<&Plugin> {
        self.plugins.iter().find(|p| p.name == name)
    }
}

/// Scan every root and parse its plugin directories.
pub fn discover() -> Discovered {
    let roots = roots();
    let mut found: BTreeMap<String, Plugin> = BTreeMap::new();
    let mut errors = Vec::new();

    for root in &roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue; // A missing plugin directory is the normal case.
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let file_name = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if file_name.starts_with('.') {
                continue;
            }
            if found.len() >= MAX_PLUGINS {
                errors.push(format!("插件数量超过 {MAX_PLUGINS}，已忽略 {file_name}"));
                break;
            }
            let manifest = dir.join("plugin.yaml");
            if !manifest.is_file() {
                continue;
            }
            match parse_plugin(&dir, &manifest) {
                Ok(plugin) => {
                    found.insert(plugin.name.clone(), plugin);
                }
                Err(err) => errors.push(format!("{file_name}: {err}")),
            }
        }
    }

    Discovered {
        plugins: found.into_values().collect(),
        roots,
        errors,
    }
}

/// Parse a single plugin.yaml. Intentionally a tiny line-based reader rather
/// than a full YAML parser: the format has three scalar keys and two lists.
fn parse_plugin(dir: &Path, manifest: &Path) -> anyhow::Result<Plugin> {
    let text = std::fs::read_to_string(manifest)?;
    if text.len() as u64 > MAX_MANIFEST_BYTES {
        anyhow::bail!("plugin.yaml 超过 64 KiB");
    }

    let mut name = String::new();
    let mut kind = String::new();
    let mut tools = Vec::new();
    let mut src = Vec::new();
    // Which list the following indented `- item` lines belong to.
    let mut active_list: Option<&str> = None;

    for raw in text.lines() {
        let line = strip_comment(raw).trim_end().to_string();
        if line.trim().is_empty() {
            continue;
        }
        let trimmed = line.trim();
        // List item: accept both `- x` (canonical YAML) and `-- x` (the form
        // used in the plugin.yaml example), with any indentation.
        if let Some(item) = trimmed.strip_prefix("-- ") {
            let value = unquote(item.trim());
            if !value.is_empty() {
                match active_list {
                    Some("tools") => tools.push(value),
                    Some("src") => src.push(value),
                    _ => {}
                }
            }
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            let value = unquote(item.trim());
            if !value.is_empty() {
                match active_list {
                    Some("tools") => tools.push(value),
                    Some("src") => src.push(value),
                    _ => {}
                }
            }
            continue;
        }
        // Scalar key at any indentation; leading whitespace is irrelevant here.
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = unquote(value.trim());
        active_list = None;
        match key.as_str() {
            "name" => name = value,
            "type" => kind = value,
            // `tool:` is a convenience alias for a single entry in `tools:`.
            "tool" if !value.is_empty() => tools.push(value),
            "tools" => {
                if value.is_empty() {
                    active_list = Some("tools");
                } else {
                    tools.extend(parse_inline_list(&value));
                }
            }
            "src" => {
                if value.is_empty() {
                    active_list = Some("src");
                } else {
                    src.extend(parse_inline_list(&value));
                }
            }
            _ => {}
        }
    }

    if name.is_empty() {
        anyhow::bail!("plugin.yaml 缺少 name");
    }
    if kind.is_empty() {
        anyhow::bail!("plugin.yaml 缺少 type");
    }
    if kind != "tool-call-render" {
        anyhow::bail!("暂不支持的插件类型 {kind}（当前仅 tool-call-render）");
    }

    tools.dedup();
    src.dedup();
    if src.len() > MAX_ASSETS_PER_PLUGIN {
        anyhow::bail!("src 文件超过 {MAX_ASSETS_PER_PLUGIN} 个");
    }

    let mut assets = Vec::new();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for rel in &src {
        let file = match safe_join(dir, rel) {
            Ok(path) => path,
            Err(err) => {
                anyhow::bail!("src 路径 {rel} 不安全：{err:#}");
            }
        };
        if !file.is_file() {
            anyhow::bail!("src 文件不存在：{rel}");
        }
        let bytes = std::fs::read(&file)?;
        for byte in &bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        let ext = file
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let asset_kind = match ext.as_str() {
            "js" | "mjs" => "js",
            "css" => "css",
            _ => "other",
        };
        assets.push(PluginAsset {
            rel: rel.replace('\\', "/"),
            kind: asset_kind,
            file,
        });
    }

    Ok(Plugin {
        name,
        kind,
        tools,
        dir: dir.to_path_buf(),
        assets,
        version: format!("{hash:016x}"),
    })
}

/// Read one asset from a validated plugin. Returns (bytes, content-type).
pub fn asset_bytes(plugin: &Plugin, rel: &str, max_bytes: u64) -> anyhow::Result<(Vec<u8>, &'static str)> {
    let asset = plugin
        .assets
        .iter()
        .find(|a| a.rel == rel)
        .ok_or_else(|| anyhow::anyhow!("插件 {} 没有声明资源 {rel}", plugin.name))?;
    let meta = std::fs::metadata(&asset.file)?;
    if meta.len() > max_bytes {
        anyhow::bail!("插件资源超过大小限制");
    }
    let bytes = std::fs::read(&asset.file)?;
    Ok((bytes, content_type(asset.kind, &asset.rel)))
}

pub const fn max_asset_bytes() -> u64 {
    MAX_ASSET_BYTES
}

fn content_type(kind: &'static str, rel: &str) -> &'static str {
    match kind {
        "js" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        _ => {
            let ext = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            match ext.as_str() {
                "json" => "application/json; charset=utf-8",
                "svg" => "image/svg+xml",
                "png" => "image/png",
                "jpg" | "jpeg" => "image/jpeg",
                "gif" => "image/gif",
                "webp" => "image/webp",
                "woff" => "font/woff",
                "woff2" => "font/woff2",
                "html" | "htm" => "text/html; charset=utf-8",
                "txt" => "text/plain; charset=utf-8",
                _ => "application/octet-stream",
            }
        }
    }
}

fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote = b'\0';
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if quote != b'\0' {
            if c == quote {
                quote = b'\0';
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value[1..value.len() - 1].to_string()
    } else {
        value.to_string()
    }
}

/// `[bash, powershell]` -> ["bash", "powershell"]; also accepts bare values.
fn parse_inline_list(value: &str) -> Vec<String> {
    let value = value.trim();
    let inner = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(value);
    inner
        .split(',')
        .map(unquote)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Minimal percent-encoding for URL query values (keeps unreserved bytes).
fn url_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_list_and_comments() {
        let line = strip_comment("tools: [bash, powershell] # comment");
        // strip_comment() cuts at the `#`, leaving the trailing space before it.
        // The .trim() on the left drops it, so the expectation is trimmed too.
        assert_eq!(line.trim(), "tools: [bash, powershell]");
        let parsed = parse_inline_list("[bash, powershell]");
        assert_eq!(parsed, vec!["bash", "powershell"]);
    }

    #[test]
    fn inline_list_values() {
        assert_eq!(parse_inline_list("[bash, powershell]"), vec!["bash", "powershell"]);
        assert_eq!(parse_inline_list("bash"), vec!["bash"]);
    }
}
