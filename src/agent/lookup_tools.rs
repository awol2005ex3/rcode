//! Local replacements for the rpi-tools standalone lookup tools.
//!
//! rpi-tools 1.1.0 removed the `grep`, `find` and `ls` `AgentTool` exports
//! (see its README, "Migrating from the standalone lookup tools"), which tells
//! embedders to "register your own AgentTool" for file lookup / listing. This
//! module does exactly that: it vendors the implementations of those tools from
//! rpi-tools 0.22.1 verbatim, re-pointing the `crate::` paths at `rpi_tools::`.
//!
//! The underlying APIs the tools rely on — `ExecutionEnv::list_dir` /
//! `read_text_file` / `canonical_path`, `FileInfo` / `FileKind`,
//! `resolve_read_tool_path`, and the `truncate` helpers — all still exist in
//! 1.1.0 with compatible signatures, so the port is mechanical. The one
//! divergence: rpi-tools 1.1.0 dropped `truncate_line_default` and
//! `GREP_MAX_LINE_LENGTH`, so those are re-declared locally below.
//!
//! Like the originals these tools are read-only and go through the
//! `FileSystem` trait, so they run against both `OsExecutionEnv` (the real
//! workspace) and any in-memory env used in tests.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use rpi_agent::agent_tool::AgentTool;
use rpi_agent::error::AgentError;
use rpi_agent::types::{AgentToolResult, TextContentOrImage, ToolResultPartial};
use rpi_ai::types::Tool;
use rpi_tools::path_utils::resolve_read_tool_path;
use rpi_tools::{ExecutionEnv, FileError, FileKind};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

// rpi-tools 1.1.0 dropped the `truncate` helpers the grep tool used for
// long-line capping. Re-declare the same values so grep output shape is
// unchanged from the 0.22.1 behaviour.
const GREP_MAX_LINE_LENGTH: usize = 500;

/// Truncate one line to [`GREP_MAX_LINE_LENGTH`] chars.
fn truncate_line_default(line: &str) -> rpi_tools::TruncateLineOutput {
    rpi_tools::truncate_line(line, GREP_MAX_LINE_LENGTH)
}

use rpi_tools::ExecutionToolContext;
use rpi_tools::truncate::{format_size, truncate_head, TruncationOptions, TruncationResult, DEFAULT_MAX_BYTES};

/// Map a `FileError` into an `AgentError::Tool` (same shape as rpi's read tool).
fn file_err_to_agent(e: FileError) -> AgentError {
    AgentError::Tool(e.to_string())
}

/// Filename component of a path string (splits on `/` and `\`).
fn basename(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

/// Directories never descended into during a `grep`/`find` walk. These are
/// build artefacts / dependency caches — huge, and on Windows full of binary
/// files (e.g. Kotlin's `lookups.tab.keystream`) whose bytes happen to be valid
/// UTF-8, so the usual "read failed ⇒ skip" guard does not catch them and grep
/// would dump pages of cache garbage into the model's context. Mirrors the
/// ignore list the Web file-tree already uses in `workspace.rs`.
const SKIPPED_DIRS: &[&str] = &[
    ".git",
    ".rcode",
    "target",
    "node_modules",
    ".idea",
    ".vscode",
    "dist",
    "build",
    "__pycache__",
];

/// `true` when a directory entry should be pruned from the walk.
fn should_skip_dir(name: &str) -> bool {
    SKIPPED_DIRS.contains(&name)
}

/// `true` if `text` (the file's UTF-8-decoded content) looks binary. ripgrep /
/// GNU grep classify a file as binary on the presence of a NUL byte; that is the
/// reliable signal on Windows, where an exec-bit check is unavailable and where
/// binary caches (`.keystream`, `.class`, …) still decode as "valid" UTF-8 while
/// carrying embedded NULs. Checking the already-read text costs nothing extra
/// and keeps binary caches out of grep output.
fn looks_binary(text: &str) -> bool {
    text.as_bytes().contains(&0)
}

// ─── grep ───────────────────────────────────────────────────────────────────

/// Default max matches. Mirrors rpi's `grep.ts::DEFAULT_LIMIT`.
const GREP_DEFAULT_LIMIT: u32 = 100;

/// Input for the grep tool. Mirrors rpi's `GrepToolInput`.
#[derive(Debug, Clone, JsonSchema, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrepInput {
    /// Search pattern (regex or literal string).
    pub pattern: String,
    /// Directory or file to search (default: current directory).
    #[serde(default)]
    pub path: Option<String>,
    /// Filter files by glob pattern, e.g. `*.rs` or `**/*.spec.ts`.
    #[serde(default)]
    pub glob: Option<String>,
    /// Case-insensitive search (default false).
    #[serde(default)]
    pub ignore_case: Option<bool>,
    /// Treat pattern as a literal string instead of regex (default false).
    #[serde(default)]
    pub literal: Option<bool>,
    /// Number of lines to show before and after each match (default 0).
    #[serde(default)]
    pub context: Option<u32>,
    /// Maximum number of matches to return (default 100).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Structured details for the grep tool. Mirrors rpi's `GrepToolDetails`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct GrepToolDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_limit_reached: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_truncated: Option<bool>,
}

/// Options for `create_grep_tool`. Empty forward-compat seam, kept for parity
/// with `ReadToolOptions`.
#[derive(Debug, Clone, Default)]
pub struct GrepToolOptions {}

/// The built-in `grep` tool. Holds an `Arc<dyn ExecutionEnv>` (read-only view).
pub struct GrepTool {
    schema: Tool,
    env: Arc<dyn ExecutionEnv>,
}

impl GrepTool {
    fn schema() -> Tool {
        let params = schemars::schema_for!(GrepInput);
        Tool {
            name: "grep".to_string(),
            description: format!(
                "Search file contents for a pattern. Returns matching lines with file paths and \
                 line numbers. Skips `.git/` directories. Output is truncated to {GREP_DEFAULT_LIMIT} \
                 matches or {kb}KB (whichever is hit first). Long lines are truncated to \
                 {GREP_MAX_LINE_LENGTH} chars.",
                kb = DEFAULT_MAX_BYTES / 1024
            ),
            parameters: rpi_ai::types::Schema::new(
                serde_json::to_value(params).unwrap_or_default(),
            ),
            constrained_sampling: None,
        }
    }
}

/// Build the `grep` tool from a context.
pub fn create_grep_tool(
    context: &ExecutionToolContext,
    options: Option<GrepToolOptions>,
) -> Arc<dyn AgentTool> {
    let _ = options; // forward-compat seam, no surface in v1
    Arc::new(GrepTool {
        schema: GrepTool::schema(),
        env: context.env().clone(),
    })
}

#[async_trait]
impl AgentTool for GrepTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }
    fn label(&self) -> &str {
        "grep"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let input: GrepInput = serde_json::from_value(params)
            .map_err(|e| AgentError::Validation(format!("grep input invalid: {e}")))?;

        let cancel = Some(&signal);
        let effective_limit = input.limit.unwrap_or(GREP_DEFAULT_LIMIT).max(1) as usize;
        let context_val = input.context.unwrap_or(0).min(u32::MAX) as usize;

        // Compile the regex. `literal` ⇒ escape; `ignore_case` ⇒ case-insensitive.
        let pattern = if input.literal.unwrap_or(false) {
            regex::escape(&input.pattern)
        } else {
            input.pattern.clone()
        };
        let re = regex::RegexBuilder::new(&pattern)
            .case_insensitive(input.ignore_case.unwrap_or(false))
            .build()
            .map_err(|e| AgentError::Validation(format!("grep pattern invalid: {e}")))?;

        // Compile the optional glob filter. `has_separator` decides whether to
        // match the full relative path (`**/*.ts`) or just the basename (`*.ts`).
        let glob: Option<(globset::GlobMatcher, bool)> = match input.glob.as_deref() {
            Some(g) if !g.is_empty() => {
                let compiled = globset::Glob::new(g)
                    .map_err(|e| AgentError::Validation(format!("grep glob invalid: {e}")))?
                    .compile_matcher();
                Some((compiled, g.contains('/')))
            }
            _ => None,
        };

        // Resolve the search path. A `.`/absent path resolves to the env cwd.
        let search_path =
            resolve_read_tool_path(&*self.env, input.path.as_deref().unwrap_or("."), cancel)
                .await
                .map_err(file_err_to_agent)?;

        // Determine dir vs file (following a symlinked root via canonical_path).
        let info = self
            .env
            .file_info(&search_path, cancel)
            .await
            .map_err(file_err_to_agent)?;
        let root_kind = if info.kind == FileKind::Symlink {
            match self.env.canonical_path(&search_path, cancel).await {
                Ok(canon) => match self.env.file_info(&canon.to_string_lossy(), cancel).await {
                    Ok(i) => i.kind,
                    Err(_) => info.kind, // treat as whatever lstat said
                },
                Err(_) => info.kind,
            }
        } else {
            info.kind
        };

        // Mutable collection state shared across the file-search helper.
        let mut matches: usize = 0;
        let mut match_limit_reached = false;
        let mut lines_truncated = false;
        let mut output_lines: Vec<String> = Vec::new();

        if root_kind == FileKind::Directory {
            // Iterative BFS walk (avoids async-recursion boxing). Sorted entries
            // for deterministic output order.
            let mut queue: VecDeque<(String, String)> = VecDeque::new();
            queue.push_back((search_path.clone(), String::new()));
            while let Some((abs_dir, rel_dir)) = queue.pop_front() {
                if matches >= effective_limit {
                    break;
                }
                let mut entries = match self.env.list_dir(&abs_dir, cancel).await {
                    Ok(e) => e,
                    Err(_) => continue, // unreadable dir — skip
                };
                entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
                for entry in entries {
                    if matches >= effective_limit {
                        match_limit_reached = true;
                        break;
                    }
                    let child_abs = entry.path.to_string_lossy().into_owned();
                    match entry.kind {
                        FileKind::Directory => {
                            // Prune `.git/` + build/dep caches (see SKIPPED_DIRS).
                            if should_skip_dir(&entry.name) {
                                continue;
                            }
                            let rel = if rel_dir.is_empty() {
                                entry.name.clone()
                            } else {
                                format!("{rel_dir}/{}", entry.name)
                            };
                            queue.push_back((child_abs, rel));
                        }
                        FileKind::File => {
                            let rel = if rel_dir.is_empty() {
                                entry.name.clone()
                            } else {
                                format!("{rel_dir}/{}", entry.name)
                            };
                            grep_search_file(
                                &*self.env,
                                cancel,
                                &re,
                                glob.as_ref(),
                                context_val,
                                effective_limit,
                                &child_abs,
                                &rel,
                                &mut matches,
                                &mut match_limit_reached,
                                &mut lines_truncated,
                                &mut output_lines,
                            )
                            .await?;
                        }
                        FileKind::Symlink => {
                            // Skip symlinks during the walk (avoids loops). The
                            // search root symlink is followed above.
                        }
                    }
                }
            }
        } else if root_kind == FileKind::File {
            let rel = basename(&search_path);
            grep_search_file(
                &*self.env,
                cancel,
                &re,
                glob.as_ref(),
                context_val,
                effective_limit,
                &search_path,
                &rel,
                &mut matches,
                &mut match_limit_reached,
                &mut lines_truncated,
                &mut output_lines,
            )
            .await?;
        } else {
            // Symlink root that didn't resolve to a file/dir (or not_supported).
            return Err(AgentError::Tool(format!(
                "Path is neither a file nor a directory: {search_path}"
            )));
        }

        if output_lines.is_empty() {
            return Ok(AgentToolResult {
                content: vec![TextContentOrImage::text("No matches found")],
                details: serde_json::Value::Null,
                ..Default::default()
            });
        }

        let raw_output = output_lines.join("\n");
        // Byte cap only — line cap disabled (match count already capped).
        let truncation = truncate_head(
            &raw_output,
            TruncationOptions {
                max_lines: Some(usize::MAX),
                max_bytes: None,
            },
        );
        let was_truncated = truncation.truncated;
        let mut output = truncation.content.clone();
        let mut details = GrepToolDetails {
            truncation: None,
            match_limit_reached: None,
            lines_truncated: None,
        };
        let mut notices: Vec<String> = Vec::new();
        if match_limit_reached {
            notices.push(format!(
                "{effective_limit} matches limit reached. Use limit={} for more, or refine pattern",
                effective_limit * 2
            ));
            details.match_limit_reached = Some(effective_limit as u32);
        }
        if was_truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
            details.truncation = Some(truncation);
        }
        if lines_truncated {
            notices.push(format!(
                "Some lines truncated to {GREP_MAX_LINE_LENGTH} chars. Use read tool to see full lines"
            ));
            details.lines_truncated = Some(true);
        }
        if !notices.is_empty() {
            output.push_str(&format!("\n\n[{}]", notices.join(". ")));
        }

        let details_value = serde_json::to_value(&details).unwrap_or(serde_json::Value::Null);
        Ok(AgentToolResult {
            content: vec![TextContentOrImage::text(output)],
            details: details_value,
            ..Default::default()
        })
    }
}

/// Search a single file for `re`, appending formatted match/context lines to
/// `output_lines` and bumping `matches`. An unreadable file (non-UTF-8, etc.)
/// is silently skipped.
#[allow(clippy::too_many_arguments)]
async fn grep_search_file(
    env: &dyn ExecutionEnv,
    cancel: Option<&CancellationToken>,
    re: &regex::Regex,
    glob: Option<&(globset::GlobMatcher, bool)>,
    context_val: usize,
    effective_limit: usize,
    abs: &str,
    rel: &str,
    matches: &mut usize,
    match_limit_reached: &mut bool,
    lines_truncated: &mut bool,
    output_lines: &mut Vec<String>,
) -> Result<(), AgentError> {
    // Glob filter (basename vs full-relative-path per `has_separator`).
    if let Some((matcher, has_sep)) = glob {
        let base = basename(abs);
        let passes = if *has_sep {
            matcher.is_match(rel)
        } else {
            matcher.is_match(&base)
        };
        if !passes {
            return Ok(());
        }
    }

    // Read; skip on failure (non-UTF-8 / unreadable).
    let text = match env.read_text_file(abs, cancel).await {
        Ok(t) => t,
        Err(_) => return Ok(()),
    };
    // Skip binary files. Build caches (`.keystream`, `.class`, …) still decode
    // as UTF-8 while carrying NUL bytes, so without this guard grep on Windows
    // dumps pages of cache garbage into the context. Mirrors ripgrep/GNU grep.
    if looks_binary(&text) {
        return Ok(());
    }
    // Normalize line endings, split on `\n`.
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    for (idx, line) in lines.iter().enumerate() {
        if *matches >= effective_limit {
            *match_limit_reached = true;
            return Ok(());
        }
        if !re.is_match(line) {
            continue;
        }
        let line_number = idx + 1; // 1-indexed.
        *matches += 1;

        if context_val == 0 {
            // No context: emit the single match line (truncated).
            let out = truncate_line_default(line);
            if out.was_truncated {
                *lines_truncated = true;
            }
            output_lines.push(format!("{rel}:{line_number}: {}", out.text));
        } else {
            // Context block: match line uses `:`, context lines use `-`.
            let start = line_number.saturating_sub(context_val).max(1);
            let end = (line_number + context_val).min(lines.len());
            for current in start..=end {
                let text_line = lines.get(current - 1).copied().unwrap_or("");
                let out = truncate_line_default(text_line);
                if out.was_truncated {
                    *lines_truncated = true;
                }
                if current == line_number {
                    output_lines.push(format!("{rel}:{current}: {}", out.text));
                } else {
                    output_lines.push(format!("{rel}-{current}- {}", out.text));
                }
            }
        }
    }
    Ok(())
}

// ─── find ───────────────────────────────────────────────────────────────────

/// Default max results. Mirrors rpi's `find.ts::DEFAULT_LIMIT`.
const FIND_DEFAULT_LIMIT: u32 = 1000;

/// Input for the find tool. Mirrors rpi's `FindToolInput`.
#[derive(Debug, Clone, JsonSchema, Deserialize)]
pub struct FindInput {
    /// Glob pattern to match files, e.g. `*.rs`, `**/*.json`, `src/**/*.spec.ts`.
    pub pattern: String,
    /// Directory to search in (default: current directory).
    #[serde(default)]
    pub path: Option<String>,
    /// Maximum number of results (default 1000).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Structured details for the find tool. Mirrors rpi's `FindToolDetails`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FindToolDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_limit_reached: Option<u32>,
}

/// Options for `create_find_tool`. Empty forward-compat seam.
#[derive(Debug, Clone, Default)]
pub struct FindToolOptions {}

/// The built-in `find` tool. Holds an `Arc<dyn ExecutionEnv>` (read-only view).
pub struct FindTool {
    schema: Tool,
    env: Arc<dyn ExecutionEnv>,
}

impl FindTool {
    fn schema() -> Tool {
        let params = schemars::schema_for!(FindInput);
        Tool {
            name: "find".to_string(),
            description: format!(
                "Search for files by glob pattern. Returns matching file paths relative to the \
                 search directory. Skips `.git/` directories. Output is truncated to {FIND_DEFAULT_LIMIT} \
                 results or {kb}KB (whichever is hit first).",
                kb = DEFAULT_MAX_BYTES / 1024
            ),
            parameters: rpi_ai::types::Schema::new(serde_json::to_value(params).unwrap_or_default()),
            constrained_sampling: None,
        }
    }
}

/// Build the `find` tool from a context.
pub fn create_find_tool(
    context: &ExecutionToolContext,
    options: Option<FindToolOptions>,
) -> Arc<dyn AgentTool> {
    let _ = options; // forward-compat seam, no surface in v1
    Arc::new(FindTool {
        schema: FindTool::schema(),
        env: context.env().clone(),
    })
}

#[async_trait]
impl AgentTool for FindTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }
    fn label(&self) -> &str {
        "find"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let input: FindInput = serde_json::from_value(params)
            .map_err(|e| AgentError::Validation(format!("find input invalid: {e}")))?;

        let cancel = Some(&signal);
        let effective_limit = input.limit.unwrap_or(FIND_DEFAULT_LIMIT).max(1) as usize;

        // Resolve the search path (read-only + fuzzy variants).
        let search_path =
            resolve_read_tool_path(&*self.env, input.path.as_deref().unwrap_or("."), cancel)
                .await
                .map_err(file_err_to_agent)?;

        // Path-not-found (checked up-front for a uniform in-process path).
        if !self
            .env
            .exists(&search_path, cancel)
            .await
            .map_err(file_err_to_agent)?
        {
            return Err(AgentError::Tool(format!("Path not found: {search_path}")));
        }

        // Compile the glob, applying the `**/`-prepend rewrite for
        // path-containing patterns. `**` alone matches everything.
        let effective_pattern = rewrite_pattern(&input.pattern);
        let matcher = globset::Glob::new(&effective_pattern)
            .map_err(|e| AgentError::Validation(format!("find pattern invalid: {e}")))?
            .compile_matcher();

        // Collect matching paths up to the limit.
        let mut collected: Vec<String> = Vec::new();
        let mut result_limit_reached = false;

        // BFS walk from the search root. Match against the relative posix path.
        let mut queue: VecDeque<(String, String)> = VecDeque::new();
        queue.push_back((search_path.clone(), String::new()));
        while let Some((abs_dir, rel_dir)) = queue.pop_front() {
            if collected.len() >= effective_limit {
                result_limit_reached = true;
                break;
            }
            let mut entries = match self.env.list_dir(&abs_dir, cancel).await {
                Ok(e) => e,
                Err(_) => continue, // unreadable dir — skip
            };
            entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            for entry in entries {
                if collected.len() >= effective_limit {
                    result_limit_reached = true;
                    break;
                }
                let child_abs = entry.path.to_string_lossy().into_owned();
                let rel = if rel_dir.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{rel_dir}/{}", entry.name)
                };
                match entry.kind {
                    FileKind::File => {
                        if matcher.is_match(&rel) {
                            collected.push(rel);
                        }
                    }
                    FileKind::Directory => {
                        // Prune `.git/` + build/dep caches (see SKIPPED_DIRS).
                        if should_skip_dir(&entry.name) {
                            continue;
                        }
                        // Directories that match the glob are reported with a
                        // trailing slash (mirrors `relativizeFindResultPath`).
                        if matcher.is_match(&rel) {
                            let mut r = rel.clone();
                            if !r.ends_with('/') {
                                r.push('/');
                            }
                            collected.push(r);
                        }
                        queue.push_back((child_abs, rel));
                    }
                    FileKind::Symlink => {
                        // Skip symlinks during the walk (avoid loops).
                    }
                }
            }
        }

        if collected.is_empty() {
            return Ok(AgentToolResult {
                content: vec![TextContentOrImage::text("No files found matching pattern")],
                details: serde_json::Value::Null,
                ..Default::default()
            });
        }

        let raw_output = collected.join("\n");
        // Byte cap only — line cap disabled (result count already capped).
        let truncation = truncate_head(
            &raw_output,
            TruncationOptions {
                max_lines: Some(usize::MAX),
                max_bytes: None,
            },
        );
        let was_truncated = truncation.truncated;
        let mut output = truncation.content.clone();
        let mut details = FindToolDetails {
            truncation: None,
            result_limit_reached: None,
        };
        let mut notices: Vec<String> = Vec::new();
        if result_limit_reached {
            notices.push(format!(
                "{effective_limit} results limit reached. Use limit={} for more, or refine pattern",
                effective_limit * 2
            ));
            details.result_limit_reached = Some(effective_limit as u32);
        }
        if was_truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
            details.truncation = Some(truncation);
        }
        if !notices.is_empty() {
            output.push_str(&format!("\n\n[{}]", notices.join(". ")));
        }

        let details_value = serde_json::to_value(&details).unwrap_or(serde_json::Value::Null);
        Ok(AgentToolResult {
            content: vec![TextContentOrImage::text(output)],
            details: details_value,
            ..Default::default()
        })
    }
}

/// Rewrite the glob pattern for path-containing patterns: a pattern that has a
/// `/` and isn't already rooted or `**`-prefixed gets a `**/` prepend so it
/// matches at any depth. Patterns with no `/` are used as-is (basename match).
fn rewrite_pattern(pattern: &str) -> String {
    if !pattern.contains('/') {
        return pattern.to_string();
    }
    if pattern == "**" || pattern.starts_with('/') || pattern.starts_with("**/") {
        return strip_native_sep(pattern);
    }
    strip_native_sep(&format!("**/{pattern}"))
}

/// Normalize any backslash separators to posix `/` (defensive — user patterns
/// on Windows may contain `\`).
fn strip_native_sep(p: &str) -> String {
    p.replace('\\', "/")
}

// ─── ls ─────────────────────────────────────────────────────────────────────

/// Default max entries. Mirrors rpi's `ls.ts::DEFAULT_LIMIT`.
const LS_DEFAULT_LIMIT: u32 = 500;

/// Input for the ls tool. Mirrors rpi's `LsToolInput`.
#[derive(Debug, Clone, JsonSchema, Deserialize)]
pub struct LsInput {
    /// Directory to list (default: current directory).
    #[serde(default)]
    pub path: Option<String>,
    /// Maximum number of entries to return (default 500).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Structured details for the ls tool. Mirrors rpi's `LsToolDetails`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LsToolDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_limit_reached: Option<u32>,
}

/// Options for `create_ls_tool`. Empty forward-compat seam.
#[derive(Debug, Clone, Default)]
pub struct LsToolOptions {}

/// The built-in `ls` tool. Holds an `Arc<dyn ExecutionEnv>` (read-only view).
pub struct LsTool {
    schema: Tool,
    env: Arc<dyn ExecutionEnv>,
}

impl LsTool {
    fn schema() -> Tool {
        let params = schemars::schema_for!(LsInput);
        Tool {
            name: "ls".to_string(),
            description: format!(
                "List directory contents. Returns entries sorted alphabetically, with a '/' suffix \
                 for directories. Includes dotfiles. Output is truncated to {LS_DEFAULT_LIMIT} entries \
                 or {kb}KB (whichever is hit first).",
                kb = DEFAULT_MAX_BYTES / 1024
            ),
            parameters: rpi_ai::types::Schema::new(serde_json::to_value(params).unwrap_or_default()),
            constrained_sampling: None,
        }
    }
}

/// Build the `ls` tool from a context.
pub fn create_ls_tool(
    context: &ExecutionToolContext,
    options: Option<LsToolOptions>,
) -> Arc<dyn AgentTool> {
    let _ = options; // no options surface in v1 (forward-compat seam)
    Arc::new(LsTool {
        schema: LsTool::schema(),
        env: context.env().clone(),
    })
}

#[async_trait]
impl AgentTool for LsTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }
    fn label(&self) -> &str {
        "ls"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let input: LsInput = serde_json::from_value(params)
            .map_err(|e| AgentError::Validation(format!("ls input invalid: {e}")))?;

        let cancel = Some(&signal);
        let effective_limit = input.limit.unwrap_or(LS_DEFAULT_LIMIT).max(1) as usize;

        // Resolve the directory path (read-only resolution + fuzzy variants).
        let dir_path =
            resolve_read_tool_path(&*self.env, input.path.as_deref().unwrap_or("."), cancel)
                .await
                .map_err(file_err_to_agent)?;

        // Path-not-found.
        if !self
            .env
            .exists(&dir_path, cancel)
            .await
            .map_err(file_err_to_agent)?
        {
            return Err(AgentError::Tool(format!("Path not found: {dir_path}")));
        }
        // Must be a directory.
        let info = self
            .env
            .file_info(&dir_path, cancel)
            .await
            .map_err(file_err_to_agent)?;
        if info.kind != FileKind::Directory {
            return Err(AgentError::Tool(format!("Not a directory: {dir_path}")));
        }

        // Read entries.
        let mut entries = self
            .env
            .list_dir(&dir_path, cancel)
            .await
            .map_err(file_err_to_agent)?;

        // Sort alphabetically, case-insensitive.
        entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

        // Format with directory indicators.
        let mut results: Vec<String> = Vec::new();
        let mut entry_limit_reached = false;
        for entry in &entries {
            if results.len() >= effective_limit {
                entry_limit_reached = true;
                break;
            }
            let suffix = if entry.kind == FileKind::Directory {
                "/"
            } else {
                ""
            };
            results.push(format!("{}{suffix}", entry.name));
        }

        if results.is_empty() {
            return Ok(AgentToolResult {
                content: vec![TextContentOrImage::text("(empty directory)")],
                details: serde_json::Value::Null,
                ..Default::default()
            });
        }

        let raw_output = results.join("\n");
        // Byte cap only — line cap disabled (entry count already capped).
        let truncation = truncate_head(
            &raw_output,
            TruncationOptions {
                max_lines: Some(usize::MAX),
                max_bytes: None,
            },
        );
        let was_truncated = truncation.truncated;
        let mut output = truncation.content.clone();
        let mut details = LsToolDetails {
            truncation: None,
            entry_limit_reached: None,
        };
        let mut notices: Vec<String> = Vec::new();
        if entry_limit_reached {
            notices.push(format!(
                "{effective_limit} entries limit reached. Use limit={} for more",
                effective_limit * 2
            ));
            details.entry_limit_reached = Some(effective_limit as u32);
        }
        if was_truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
            details.truncation = Some(truncation);
        }
        if !notices.is_empty() {
            output.push_str(&format!("\n\n[{}]", notices.join(". ")));
        }

        let details_value = serde_json::to_value(&details).unwrap_or(serde_json::Value::Null);
        Ok(AgentToolResult {
            content: vec![TextContentOrImage::text(output)],
            details: details_value,
            ..Default::default()
        })
    }
}
