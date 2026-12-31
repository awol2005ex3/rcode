//! Skills discovered from `.agents/skills` in the OS user directory and in the
//! workspace. This is deliberately *data*, not a plugin system: a skill is a
//! `SKILL.md` with a small YAML frontmatter (`name` / `description`), and the
//! agent only sees a catalogue in its system prompt. It calls the read-only
//! `load_skill` tool to pull the full instructions when a task matches.
//!
//! Workspace skills win over user-level skills with the same name, matching
//! the usual "project config overrides global config" rule.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use rpi_ai::Tool;
use rpi_ai::types::Schema;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use crate::workspace::safe_join;

const MAX_SKILL_BYTES: u64 = 512 * 1024;
const MAX_BUNDLED_FILE_BYTES: u64 = 256 * 1024;
const MAX_CATALOGUE_ENTRIES: usize = 80;

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The markdown body (frontmatter stripped).
    pub body: String,
    /// Directory used to resolve bundled files for this skill.
    pub dir: PathBuf,
    /// Absolute path of the SKILL.md, shown to the model for orientation.
    pub file: PathBuf,
    /// "user" or "workspace".
    pub source: &'static str,
}

impl Skill {
    pub fn view(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "source": self.source,
            "path": self.file.to_string_lossy(),
        })
    }
}

/// Discovery roots, in precedence order (later entries overwrite earlier).
pub fn roots(workspace: &Path) -> Vec<(PathBuf, &'static str)> {
    let mut out = Vec::new();
    if let Some(home) = dirs::home_dir() {
        out.push((home.join(".agents"), "user"));
    }
    out.push((workspace.join(".agents"), "workspace"));
    out
}

/// Scan `<root>/.agents/skills/<name>/SKILL.md` and also bare
/// `<root>/.agents/skills/<name>.md` files. Only one level is visited: a
/// skill's own `.git`/assets must never be mistaken for other skills.
pub fn discover(workspace: &Path) -> Vec<Skill> {
    let mut found: BTreeMap<String, Skill> = BTreeMap::new();
    for (root, source) in roots(workspace) {
        let dir = root.join("skills");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let file_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if file_name.starts_with('.') {
                continue;
            }
            let (skill_file, skill_dir, fallback) = if path.is_dir() {
                let file = path.join("SKILL.md");
                if !file.is_file() {
                    continue;
                }
                (file, path.clone(), file_name)
            } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                let stem = path
                    .file_stem()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (path.clone(), dir.clone(), stem)
            } else {
                continue;
            };
            if let Some(skill) = parse_skill(&skill_file, &skill_dir, &fallback, source) {
                found.insert(skill.name.clone(), skill);
            }
        }
    }
    found.into_values().collect()
}

pub fn parse_skill(
    file: &Path,
    dir: &Path,
    fallback_name: &str,
    source: &'static str,
) -> Option<Skill> {
    let text = std::fs::read_to_string(file).ok()?;
    if text.len() as u64 > MAX_SKILL_BYTES {
        tracing::warn!("skill too large, skipped: {}", file.display());
        return None;
    }
    let (frontmatter, body) = split_frontmatter(&text);
    let name = frontmatter
        .get("name")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_name)
        .to_string();
    let description = frontmatter
        .get("description")
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| first_line(&body));
    Some(Skill {
        name,
        description,
        body,
        dir: dir.to_path_buf(),
        file: file.to_path_buf(),
        source,
    })
}

/// Minimal frontmatter reader: enough for `name` / `description` scalar and
/// folded (`>` / `|`) values. Pulling in a YAML crate for two string keys
/// would be heavier than the whole feature.
pub(crate) fn split_frontmatter(text: &str) -> (BTreeMap<String, String>, String) {
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    if lines.first().map(|l| l.trim()) != Some("---") {
        return (map, normalized);
    }
    let Some(end) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, l)| l.trim() == "---")
        .map(|(i, _)| i)
    else {
        return (map, normalized);
    };

    let mut folded: Option<String> = None;
    for line in &lines[1..end] {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(key) = folded.as_ref() {
                let entry = map.entry(key.clone()).or_default();
                if !entry.is_empty() {
                    entry.push(' ');
                }
                entry.push_str(line.trim());
            }
            continue;
        }
        folded = None;
        let Some((key, raw)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = raw.trim();
        if matches!(value, ">" | "|") || value.starts_with(">-") || value.starts_with("|-") {
            map.insert(key.clone(), String::new());
            folded = Some(key);
        } else {
            map.insert(key, unquote(value));
        }
    }
    // Folded scalars are descriptions, not code: whitespace is irrelevant.
    for value in map.values_mut() {
        *value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    let body = lines[end + 1..].join("\n");
    (map, body)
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

fn first_line(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        format!("{}…", flat.chars().take(max).collect::<String>())
    }
}

/// Appended to the system prompt. Only names + descriptions are inlined: the
/// full skill bodies stay on disk until the model actually needs one.
pub fn prompt_section(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n## Skills\n\
         Reusable instructions live in `.agents/skills` (workspace and OS user directory). \
         When a task matches a skill's description, call `load_skill` with its exact `name` \
         FIRST and follow the loaded instructions. Use `load_skill` again with `file` to read \
         bundled reference files; do not guess their paths.\n",
    );
    for skill in skills.iter().take(MAX_CATALOGUE_ENTRIES) {
        out.push_str(&format!(
            "- `{}` [{}]: {}\n",
            skill.name,
            skill.source,
            one_line(&skill.description, 220)
        ));
    }
    if skills.len() > MAX_CATALOGUE_ENTRIES {
        out.push_str(&format!(
            "- … and {} more skills (use `load_skill` with a name to inspect).\n",
            skills.len() - MAX_CATALOGUE_ENTRIES
        ));
    }
    out
}

pub(crate) fn bundled_files(dir: &Path) -> Vec<String> {
    WalkDir::new(dir)
        .max_depth(2)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(name.as_ref(), ".git" | "node_modules" | "target")
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| {
            e.path()
                .strip_prefix(dir)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        })
        .take(40)
        .collect()
}

/// Read-only tool: returns a skill's full instructions, or one bundled file.
pub struct SkillTool {
    schema: Tool,
    skills: Arc<Vec<Skill>>,
}

impl SkillTool {
    pub fn new(skills: Arc<Vec<Skill>>) -> Self {
        Self {
            schema: Tool {
                name: "load_skill".into(),
                description: "Load the full instructions of a skill listed in the system prompt. \
                              Call this before starting a task that matches a skill's description. \
                              Optional `file` reads one bundled reference file by its relative path."
                    .into(),
                parameters: Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "Exact skill name from the catalogue" },
                        "file": { "type": "string", "description": "Optional bundled file, relative to the skill folder" }
                    },
                    "required": ["name"]
                })),
                constrained_sampling: None,
            },
            skills,
        }
    }

    pub fn names(&self) -> Vec<String> {
        self.skills.iter().map(|s| s.name.clone()).collect()
    }
}

#[async_trait]
impl AgentTool for SkillTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "load_skill"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let name = params["name"].as_str().unwrap_or("").trim();
        let Some(skill) = self
            .skills
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
        else {
            // A missing name is a model mistake, not a tool failure: answering
            // with the catalogue avoids an error/retry loop.
            return Ok(AgentToolResult::text(format!(
                "未知技能 `{name}`。可用技能：{}",
                self.names().join(", ")
            )));
        };

        if let Some(rel) = params["file"].as_str().filter(|s| !s.trim().is_empty()) {
            let path = match safe_join(&skill.dir, rel) {
                Ok(path) => path,
                Err(err) => {
                    return Ok(AgentToolResult::text(format!(
                        "技能文件 {rel} 不可用：{err:#}"
                    )));
                }
            };
            let Ok(meta) = std::fs::metadata(&path) else {
                return Ok(AgentToolResult::text(format!(
                    "技能 {name} 没有文件 {rel}"
                )));
            };
            if meta.len() > MAX_BUNDLED_FILE_BYTES {
                return Ok(AgentToolResult::text(format!(
                    "技能文件 {rel} 超过 256 KiB，未读取"
                )));
            }
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|_| "<binary or non-UTF8 file>".into());
            return Ok(AgentToolResult::text(format!(
                "# Skill file: {name}/{rel}\n\n{content}"
            )));
        }

        let files = bundled_files(&skill.dir);
        let mut out = format!(
            "# Skill: {}\nSource: {}\n\n{}",
            skill.name,
            skill.file.display(),
            skill.body
        );
        if !files.is_empty() {
            out.push_str("\n\n## Bundled files (read with load_skill's `file`)\n");
            for file in files {
                out.push_str(&format!("- {file}\n"));
            }
        }
        Ok(AgentToolResult::text(out))
    }
}
