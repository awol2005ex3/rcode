//! Custom `edit` tool for rcode — extends rpi-tools' built-in edit with
//! line-range targeting, an `expectedOccurrences` escape hatch, and richer
//! failure diagnostics. Mirrors the rpi semantics for the common
//! "unique oldText" case, so existing calls keep working unchanged.
//!
//! Schema (per edit):
//! ```json
//! {
//!   "path": "src/foo.rs",
//!   "edits": [
//!     // mode 1: text match (default). oldText must be unique in the file
//!     // unless `expectedOccurrences` is declared.
//!     { "oldText": "...", "newText": "..." },
//!     // mode 2: text match with explicit multiplicity.
//!     { "oldText": "...", "newText": "...", "expectedOccurrences": 3 },
//!     // mode 3: line-range replace. oldText optional sanity check.
//!     { "startLine": 12, "endLine": 18, "newText": "..." },
//!     // mode 3 with sanity check.
//!     { "startLine": 12, "endLine": 18, "oldText": "...", "newText": "..." }
//!   ]
//! }
//! ```
//!
//! Pipeline: `read_text_file` → `strip_bom` → `detect_line_ending` →
//! `normalize_to_lf` → resolve every edit to a byte range on the LF-normalized
//! content → overlap check → apply in reverse → `restore_line_endings` →
//! `write_file`. The diff/patch in the details match rpi's
//! `generate_diff_string` / `generate_unified_patch`.
//!
//! We deliberately skip the rpi fuzzy-match fallback (NFKC / smart-quote /
//! trailing-whitespace normalization) for splicing: it shifts byte offsets and
//! risks corrupting untouched regions. Instead, when oldText has no exact hit
//! on the LF-normalized content, the `not_found` error surfaces a "most
//! similar region" hint so the model can self-correct on the next try.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::FutureExt;
use rpi_agent::error::AgentError;
use rpi_agent::types::{AgentToolResult, TextContentOrImage, ToolResultPartial};
use rpi_agent::AgentTool;
use rpi_ai::types::{ConstrainedSamplingConfig, ConstrainedStrictness, Schema, Tool};
use rpi_tools::{
    resolve_tool_path, with_file_mutation_queue, FileContent, FileError, FileErrorCode,
    MutatingEnv,
};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::edit_diff_util::{
    detect_line_ending, find_all_matches, generate_diff_string, generate_unified_patch,
    line_range, normalize_for_fuzzy_match, normalize_to_lf, preview_region, restore_line_endings,
    strip_bom, total_lines,
};

// ---------------------------------------------------------------------------
// Input schema
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct EditInput {
    pub path: String,
    #[serde(default)]
    pub edits: Vec<ReplaceEditJson>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceEditJson {
    /// Text to find. Optional when `startLine`/`endLine` are provided.
    #[serde(default)]
    pub old_text: Option<String>,
    /// Replacement text. Use "" to delete the matched region.
    pub new_text: String,
    /// 1-based line number where the replacement region starts. Inclusive.
    #[serde(default)]
    pub start_line: Option<usize>,
    /// 1-based line number where the replacement region ends. Inclusive.
    /// Defaults to `startLine` when omitted.
    #[serde(default)]
    pub end_line: Option<usize>,
    /// When matching by `oldText`, declare how many occurrences to replace.
    /// Required (and must equal the actual count) if `oldText` is not unique.
    #[serde(default)]
    pub expected_occurrences: Option<usize>,
}

fn edit_tool_schema() -> Tool {
    let params = serde_json::json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Path to the file to edit, relative to the workspace root."
            },
            "edits": {
                "type": "array",
                "minItems": 1,
                "description": "One or more targeted replacements. Each edit is matched against the same original file snapshot, not incrementally after earlier edits. Do not include overlapping edits.",
                "items": {
                    "type": "object",
                    "properties": {
                        "oldText": {
                            "type": "string",
                            "description": "Exact text to find. Required when matching by content; omit when using startLine/endLine. Must be unique in the file unless expectedOccurrences is declared. Copy it verbatim from the read output — no line-number prefixes, no re-indentation."
                        },
                        "newText": {
                            "type": "string",
                            "description": "Replacement text. Use an empty string to delete the matched region."
                        },
                        "startLine": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "1-based line number where the replacement region starts. When set, the entire line range [startLine, endLine] is replaced by newText — use this when it's easier to cite line numbers than to reproduce a long exact snippet."
                        },
                        "endLine": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "1-based end line (inclusive). Defaults to startLine when omitted."
                        },
                        "expectedOccurrences": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "When matching by oldText and the text occurs multiple times, declare the exact count here to replace all of them. Must equal the actual occurrence count. Without this field, non-unique oldText is an error."
                        }
                    },
                    "required": ["newText"]
                }
            }
        },
        "required": ["path", "edits"]
    });
    Tool {
        name: "edit".to_string(),
        description: "Edit a single file with targeted replacements. Three modes per edit: (1) content match — set oldText + newText, oldText must be unique unless you also pass expectedOccurrences; (2) line-range replace — set startLine/endLine + newText, replacing that entire line range, useful when it's easier to cite line numbers than to copy a long snippet; (3) line-range with sanity check — startLine/endLine + newText + oldText, where oldText must appear inside the selected lines. Before editing, use read to inspect the target region and copy oldText verbatim (no line-number prefixes, no re-indentation). If an edit fails, read the target region again and rebuild it. The diff tool card shows exactly what changed after each successful edit.".to_string(),
        parameters: Schema::new(params),
        constrained_sampling: Some(ConstrainedSamplingConfig::JsonSchema {
            strict: ConstrainedStrictness::Prefer,
        }),
    }
}

// ---------------------------------------------------------------------------
// Tool
// ---------------------------------------------------------------------------

pub struct RcodeEditTool {
    schema: Tool,
    env: Arc<dyn MutatingEnv>,
}

impl RcodeEditTool {
    pub fn new(env: Arc<dyn MutatingEnv>) -> Self {
        Self {
            schema: edit_tool_schema(),
            env,
        }
    }
}

/// A byte-range replacement, resolved against the LF-normalized content.
#[derive(Debug, Clone)]
struct ResolvedEdit {
    edit_index: usize,
    start_byte: usize,
    end_byte: usize,
    new_text: String,
}

#[derive(Debug)]
struct ApplyOutcome {
    base_content: String,
    new_content: String,
    first_changed_line: Option<usize>,
    /// Non-fatal adjustments (e.g. a stale `endLine` clamped to EOF) surfaced
    /// to the model so it knows its view of the file may be out of date.
    notes: Vec<String>,
}

#[async_trait]
impl AgentTool for RcodeEditTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "edit"
    }

    fn prepare_arguments(
        &self,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, AgentError> {
        Ok(prepare_edit_arguments(args))
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let input: EditInput = serde_json::from_value(params)
            .map_err(|e| AgentError::Validation(format!("edit input invalid: {e}")))?;

        if input.edits.is_empty() {
            return Err(AgentError::Tool(
                "edit input is invalid: edits must contain at least one replacement.".into(),
            ));
        }

        let path = input.path.clone();
        let path_for_msg = path.clone();
        let edits = input.edits;
        let edits_count = edits.len();

        let env = self.env.clone();
        let abs: PathBuf = resolve_tool_path(env.as_env(), &path, Some(&signal))
            .await
            .map_err(file_err_to_agent)?
            .into();
        let abs_str = abs.to_string_lossy().into_owned();

        let env2 = env.clone();
        let abs2 = abs_str.clone();
        let path2 = path.clone();
        let edits2 = edits.clone();
        let outcome: Result<ApplyOutcome, FileError> = with_file_mutation_queue(
            &*env,
            &abs_str,
            &signal,
            move |cancel: &CancellationToken| {
                async move {
                    apply_edits(&env2, &abs2, &path2, &edits2, cancel).await
                }
                .boxed()
            },
        )
        .await;

        let outcome = outcome.map_err(file_err_to_agent)?;
        let diff = generate_diff_string(&outcome.base_content, &outcome.new_content, 4);
        let patch = generate_unified_patch(
            &path_for_msg,
            &outcome.base_content,
            &outcome.new_content,
        );

        let details = serde_json::json!({
            "diff": diff.diff,
            "patch": patch,
            "firstChangedLine": diff.first_changed_line,
        });

        let mut message = format!(
            "Successfully replaced {edits_count} block(s) in {path_for_msg}."
        );
        for note in &outcome.notes {
            message.push('\n');
            message.push_str(note);
        }

        Ok(AgentToolResult {
            content: vec![TextContentOrImage::text(message)],
            details,
            ..Default::default()
        })
    }
}

// ---------------------------------------------------------------------------
// Apply pipeline
// ---------------------------------------------------------------------------

async fn apply_edits(
    env: &Arc<dyn MutatingEnv>,
    abs: &str,
    path: &str,
    edits: &[ReplaceEditJson],
    cancel: &CancellationToken,
) -> Result<ApplyOutcome, FileError> {
    if cancel.is_cancelled() {
        return Err(FileError::new(FileErrorCode::Aborted, "Operation aborted"));
    }

    let info = env.as_env().file_info(abs, Some(cancel)).await?;
    if !matches!(
        info.kind,
        rpi_tools::FileKind::File | rpi_tools::FileKind::Symlink
    ) {
        return Err(FileError::new(
            FileErrorCode::Invalid,
            format!("Could not edit file: {path}. Path is not a file."),
        )
        .with_path(path));
    }

    let read = env.as_env().read_text_file(abs, Some(cancel)).await?;
    if cancel.is_cancelled() {
        return Err(FileError::new(FileErrorCode::Aborted, "Operation aborted"));
    }

    let (bom, original) = strip_bom(&read);
    let original_ending = detect_line_ending(original);
    let normalized = normalize_to_lf(original);

    // Resolve every edit against the LF-normalized content using exact string
    // matching. See the module-level comment for why we skip rpi's fuzzy
    // fallback for splicing.
    let total = edits.len();
    let mut resolved: Vec<ResolvedEdit> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for (idx, edit) in edits.iter().enumerate() {
        resolved.extend(resolve_edit(&normalized, edit, idx, total, path, &mut notes)?);
    }

    // Sort by start offset; reject overlaps.
    resolved.sort_by_key(|r| r.start_byte);
    for pair in resolved.windows(2) {
        let prev = &pair[0];
        let cur = &pair[1];
        if prev.end_byte > cur.start_byte {
            return Err(invalid(
                format!(
                    "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                    prev.edit_index, cur.edit_index
                ),
                path,
            ));
        }
    }

    // Apply in reverse so earlier offsets remain valid.
    let mut new_content = normalized.clone();
    for r in resolved.iter().rev() {
        if r.end_byte <= new_content.len() {
            new_content.replace_range(r.start_byte..r.end_byte, &r.new_text);
        }
    }

    if new_content == normalized {
        return Err(invalid(
            if total == 1 {
                format!("No changes made to {path}. The replacement produced identical content.")
            } else {
                format!("No changes made to {path}. The replacements produced identical content.")
            },
            path,
        ));
    }

    let final_content = format!(
        "{bom}{}",
        restore_line_endings(&new_content, original_ending)
    );
    if cancel.is_cancelled() {
        return Err(FileError::new(FileErrorCode::Aborted, "Operation aborted"));
    }
    env.as_env()
        .write_file(abs, FileContent::Text(final_content), Some(cancel))
        .await?;

    let first_changed_line = diff_first_changed_line(&normalized, &new_content);
    Ok(ApplyOutcome {
        base_content: normalized,
        new_content,
        first_changed_line,
        notes,
    })
}

fn resolve_edit(
    normalized: &str,
    edit: &ReplaceEditJson,
    idx: usize,
    total: usize,
    path: &str,
    notes: &mut Vec<String>,
) -> Result<Vec<ResolvedEdit>, FileError> {
    let has_range = edit.start_line.is_some() || edit.end_line.is_some();
    let old_text_raw = edit.old_text.clone().unwrap_or_default();
    let new_text = normalize_to_lf(&edit.new_text);

    if has_range {
        let start_line = edit.start_line.unwrap_or_else(|| edit.end_line.unwrap_or(0));
        let mut end_line = edit.end_line.unwrap_or(start_line);
        if start_line == 0 || end_line < start_line {
            return Err(invalid(
                format!(
                    "edits[{idx}]: invalid line range {start_line}..={end_line}. Lines are 1-based and endLine must be >= startLine."
                ),
                path,
            ));
        }
        // Line numbers are often copied from an earlier `read`: an earlier
        // edit in the same session may have shortened the file. Clamping an
        // out-of-range endLine to EOF keeps "replace/delete through the end"
        // working instead of forcing another round trip. A startLine past EOF
        // still errors — there is no region left to target there.
        let file_lines = total_lines(normalized);
        if end_line > file_lines && start_line <= file_lines {
            notes.push(format!(
                "edits[{idx}]: endLine {end_line} 超出文件末尾（当前共 {file_lines} 行），已按第 {file_lines} 行处理；若位置不符请重新读取文件。"
            ));
            end_line = file_lines;
        }
        let (start, end) = line_range(normalized, start_line, end_line)
            .map_err(|e| invalid(format!("edits[{idx}]: {e}"), path))?;
        if !old_text_raw.is_empty() {
            let region = &normalized[start..end];
            let old_norm = normalize_to_lf(&old_text_raw);
            if !region.contains(&old_norm) {
                return Err(invalid(
                    format!(
                        "edits[{idx}]: oldText sanity check failed for lines {start_line}..={end_line} in {path}. The selected region does not contain the provided oldText. Region content:\n{}",
                        preview_region(region)
                    ),
                    path,
                ));
            }
        }
        return Ok(vec![ResolvedEdit {
            edit_index: idx,
            start_byte: start,
            end_byte: end,
            new_text,
        }]);
    }

    // Content-match mode.
    if old_text_raw.is_empty() {
        return Err(invalid(
            if total == 1 {
                "oldText must not be empty (or provide startLine/endLine).".to_string()
            } else {
                format!("edits[{idx}].oldText must not be empty (or provide startLine/endLine).")
            },
            path,
        ));
    }
    let old_norm = normalize_to_lf(&old_text_raw);
    let matches = find_all_matches(normalized, &old_norm);

    if matches.is_empty() {
        return Err(not_found(path, idx, total, normalized, &old_norm));
    }

    if matches.len() > 1 {
        match edit.expected_occurrences {
            None => {
                return Err(duplicate(
                    path,
                    idx,
                    total,
                    matches.len(),
                    normalized,
                    &old_norm,
                ));
            }
            Some(expected) if expected != matches.len() => {
                return Err(invalid(
                    format!(
                        "edits[{idx}]: expectedOccurrences={expected} but found {} occurrence(s) of oldText in {path}. Adjust expectedOccurrences to {} or include more surrounding context to make oldText unique.",
                        matches.len(),
                        matches.len()
                    ),
                    path,
                ));
            }
            _ => {}
        }
    }

    Ok(matches
        .into_iter()
        .map(|(s, e)| ResolvedEdit {
            edit_index: idx,
            start_byte: s,
            end_byte: e,
            new_text: new_text.clone(),
        })
        .collect())
}

fn diff_first_changed_line(old: &str, new: &str) -> Option<usize> {
    generate_diff_string(old, new, 4).first_changed_line
}

fn prepare_edit_arguments(input: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;

    let mut args = match input {
        Value::Object(m) => m,
        other => return other,
    };

    if let Some(edits_val) = args.get("edits").cloned() {
        let normalized = match edits_val {
            Value::String(s) => parse_edits_string(&s),
            value if is_single_edit_object(&value) => Some(Value::Array(vec![value])),
            value @ Value::Array(_) => Some(value),
            _ => None,
        };
        if let Some(edits) = normalized {
            args.insert("edits".to_string(), edits);
        }
    }

    // rpi validates the schema immediately after this hook, so recover the
    // flat form here. Models sometimes emit `path`/`startLine`/`endLine`/
    // `newText` at the root instead of nesting a single edit in `edits`.
    if !has_edits_array(&args) {
        if let Some(edit) = edit_from_root_fields(&args) {
            args.insert("edits".to_string(), Value::Array(vec![edit]));
            for key in ROOT_EDIT_KEYS {
                args.remove(*key);
            }
            return Value::Object(args);
        }
    }

    // Legacy root oldText/newText alongside an existing `edits` array: keep
    // the historical "append one edit" behaviour.
    let has_legacy = matches!(args.get("oldText"), Some(Value::String(_)))
        && matches!(args.get("newText"), Some(Value::String(_)));
    if has_legacy {
        let old_text = args
            .get("oldText")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let new_text = args
            .get("newText")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut edits_arr = match args.get("edits").cloned() {
            Some(Value::Array(a)) => a,
            _ => Vec::new(),
        };
        edits_arr.push(serde_json::json!({ "oldText": old_text, "newText": new_text }));
        args.remove("oldText");
        args.remove("newText");
        args.insert("edits".to_string(), Value::Array(edits_arr));
    }
    Value::Object(args)
}

const ROOT_EDIT_KEYS: &[&str] = &[
    "oldText",
    "old_text",
    "newText",
    "new_text",
    "startLine",
    "start_line",
    "endLine",
    "end_line",
    "expectedOccurrences",
    "expected_occurrences",
];

fn is_single_edit_object(value: &serde_json::Value) -> bool {
    value.as_object().is_some_and(|o| {
        o.contains_key("newText")
            || o.contains_key("new_text")
            || o.contains_key("startLine")
            || o.contains_key("start_line")
    })
}

fn has_edits_array(args: &serde_json::Map<String, serde_json::Value>) -> bool {
    matches!(args.get("edits"), Some(serde_json::Value::Array(a)) if !a.is_empty())
}

fn get_alias<'a>(
    args: &'a serde_json::Map<String, serde_json::Value>,
    camel: &str,
    snake: &str,
) -> Option<&'a serde_json::Value> {
    args.get(camel).or_else(|| args.get(snake))
}

/// Line numbers are sometimes emitted as strings ("696") by weaker models.
fn coerce_int(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => match s.trim().parse::<u64>() {
            Ok(n) => serde_json::Value::from(n),
            Err(_) => value.clone(),
        },
        _ => value.clone(),
    }
}

fn edit_from_root_fields(args: &serde_json::Map<String, serde_json::Value>) -> Option<serde_json::Value> {
    use serde_json::{Map, Value};

    let new_text = get_alias(args, "newText", "new_text")?;
    if !new_text.is_string() {
        return None;
    }
    let old_text = get_alias(args, "oldText", "old_text");
    let start_line = get_alias(args, "startLine", "start_line");
    let end_line = get_alias(args, "endLine", "end_line");
    if old_text.is_none() && start_line.is_none() && end_line.is_none() {
        return None;
    }

    let mut edit = Map::new();
    if let Some(v) = old_text {
        edit.insert("oldText".to_string(), v.clone());
    }
    if let Some(v) = start_line {
        edit.insert("startLine".to_string(), coerce_int(v));
    }
    if let Some(v) = end_line {
        edit.insert("endLine".to_string(), coerce_int(v));
    }
    if let Some(v) = get_alias(args, "expectedOccurrences", "expected_occurrences") {
        edit.insert("expectedOccurrences".to_string(), coerce_int(v));
    }
    edit.insert("newText".to_string(), new_text.clone());
    Some(Value::Object(edit))
}

/// Parse a stringified `edits` value, tolerating the missing-object-close
/// corruption seen with weaker models: `[{"oldText":"...","newText":"..."}]`
/// arrives as `[{"oldText":"...","newText":"..."}]}` or with other trailing
/// brace noise. Rebuild `}]` after the last complete string value and retry.
fn parse_edits_string(s: &str) -> Option<serde_json::Value> {
    use serde_json::Value;

    if let Ok(v) = serde_json::from_str::<Value>(s) {
        if v.is_array() || is_single_edit_object(&v) {
            return Some(if v.is_array() {
                v
            } else {
                Value::Array(vec![v])
            });
        }
    }

    let trimmed = s.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    // Real model output that fails whole-string parsing is usually a long,
    // multi-edit array whose tail is damaged (a dropped `}` on the last object,
    // or a stray trailing `}`), or that was cut off mid-object. The single-object
    // "last quote" fallback below only rescues one short object, so recover the
    // array element-by-element first and keep every leading well-formed edit.
    if let Some(repaired) = repair_edits_array(trimmed) {
        return Some(repaired);
    }
    let last_quote = {
        let mut escaped = false;
        let mut last = None;
        for (i, ch) in trimmed.char_indices() {
            if escaped {
                escaped = false;
            } else {
                match ch {
                    '\\' => escaped = true,
                    '"' => last = Some(i),
                    _ => {}
                }
            }
        }
        last?
    };
    let head = &trimmed[..=last_quote];
    for suffix in ["}]", "}]}]", "]}", "]", "}"] {
        let candidate = format!("{head}{suffix}");
        if let Ok(v) = serde_json::from_str::<Value>(&candidate) {
            if v.is_array() || is_single_edit_object(&v) {
                return Some(if v.is_array() {
                    v
                } else {
                    Value::Array(vec![v])
                });
            }
        }
    }
    None
}

/// Recover the edits array element-by-element: find each top-level `{ ... }`
/// object inside the outer `[ ... ]` (skipping escaped content inside strings),
/// parse each one on its own, and stop at the first object that fails. This
/// rescues multi-edit arrays whose tail was truncated or brace-corrupted — the
/// damaged last object is dropped and the earlier, well-formed edits survive.
fn repair_edits_array(s: &str) -> Option<serde_json::Value> {
    use serde_json::Value;

    // Real model output that fails whole-string parsing corrupts in two distinct
    // ways, so repair in two passes.
    //
    // Pass 1 — escape raw control characters inside string literals. When the
    // model stringifies a JSON array it sometimes leaves literal newlines inside
    // string *values* (e.g. a long `newText` block). JSON forbids raw control
    // chars in strings, so re-quote them as `\n`. This is the dominant failure
    // for large enum-listing edits.
    let escaped = escape_control_chars_in_strings(s);

    // Pass 2 — close a truncated tail. After escaping, track string/brace depth
    // at the end: if we are mid-string, terminate it (dropping a pending lone
    // `\` so the closing quote isn't escaped away); then close every open object
    // and the outer array. The model very often emits a complete edit and simply
    // drops the final `}` / `]`, or leaves one stray `}`.
    let mut closed = close_truncated_tail(&escaped);

    // A stray `}` after the array already closed is common junk; retry without it.
    if serde_json::from_str::<Value>(&closed).is_err() {
        let trimmed = closed.trim_end();
        if trimmed.ends_with("]}") {
            closed = trimmed[..trimmed.len() - 1].to_string();
        }
    }

    if let Ok(v) = serde_json::from_str::<Value>(&closed) {
        if v.is_array() {
            return Some(v);
        }
    }

    // Pass 3 — the tail-close above fixes a truncated *tail*, but some real
    // outputs are damaged in the *middle*: the model writes the array's `]`
    // where the object's `}` belongs (e.g. `...);"], {"newText": ...`), so the
    // whole-document parse still fails even after closing the tail. Recover the
    // array element-by-element instead: each well-formed top-level `{...}` is
    // parsed on its own and kept, and a `]` met while inside an object is
    // treated as that object's close. Any damaged tail is dropped, so the
    // leading valid edit(s) survive. The edit tool then validates oldText
    // against the file: a recovered-but-partial oldText either matches and
    // replaces correctly, or fails cleanly — never a silent wrong write.
    if let Some(v) = scan_array_elements(&escaped) {
        return Some(v);
    }
    None
}

/// Escape raw control characters (newline, CR, tab) that appear inside a JSON
/// string literal. String/escape state is tracked so structural characters
/// outside strings are left untouched.
fn escape_control_chars_in_strings(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in s.chars() {
        if in_string {
            if escaped {
                escaped = false;
                out.push(ch);
            } else {
                match ch {
                    '\\' => {
                        escaped = true;
                        out.push(ch);
                    }
                    '"' => {
                        in_string = false;
                        out.push(ch);
                    }
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    _ => out.push(ch),
                }
            }
        } else {
            match ch {
                '"' => {
                    in_string = true;
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
    }
    out
}

/// Close a truncated JSON tail: if parsing ends mid-string, terminate it (and
/// drop a trailing lone `\`); then append the `}`s / `]` needed to balance the
/// open braces/brackets. Returns a best-effort complete document.
fn close_truncated_tail(s: &str) -> String {
    let mut in_string = false;
    let mut escaped = false;
    let mut depth: usize = 0;
    for ch in s.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else {
                match ch {
                    '\\' => escaped = true,
                    '"' => in_string = false,
                    _ => {}
                }
            }
        } else {
            match ch {
                '"' => in_string = true,
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }

    let mut out = s.to_string();
    if in_string {
        out = out.trim_end().to_string();
        if out.ends_with('\\') {
            out.pop();
        }
        out.push('"');
        // Re-measure depth after terminating the string (closing it can't change
        // brace depth, but be safe).
    }
    if depth > 0 {
        for _ in 0..depth {
            out.push('}');
        }
        out.push(']');
    } else {
        // The object(s) balanced but the outer array was never closed.
        out.push(']');
    }
    out
}
/// Recover array elements one at a time from a damaged edits string. Walks the
/// outer `[ ... ]`, treating each top-level `{ ... }` as an edit object and
/// parsing it independently. A `]` encountered while inside an object (the model
/// writing the array's close where the object's `}` belongs) is treated as that
/// object's close and the array ends there. A truncated final object is closed
/// best-effort and parsed; if it still fails it is dropped. Returns the leading
/// well-formed edits, or `None` when nothing usable is found.
fn scan_array_elements(s: &str) -> Option<serde_json::Value> {
    use serde_json::Value;

    let start = s.find('[')?;
    let bytes = s.as_bytes();
    let mut out: Vec<Value> = Vec::new();
    let mut i = start + 1;
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut obj_start: Option<usize> = None;

    while i < bytes.len() {
        let ch = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match ch {
            b'"' => {
                in_string = true;
                i += 1;
            }
            b'{' => {
                if depth == 0 {
                    obj_start = Some(i);
                }
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if let Some(st) = obj_start.take() {
                        if let Ok(v) = serde_json::from_str::<Value>(&s[st..=i]) {
                            if v.is_object() {
                                out.push(v);
                            }
                        }
                    }
                }
                i += 1;
            }
            b']' => {
                // `]` where an object's `}` was expected: close that object and
                // stop (the model misplaced the array's close).
                if depth > 0 {
                    if let Some(st) = obj_start.take() {
                        if let Ok(v) = serde_json::from_str::<Value>(&format!("{}{}", &s[st..i], "}")) {
                            if v.is_object() {
                                out.push(v);
                            }
                        }
                    }
                }
                break;
            }
            _ => {
                i += 1;
            }
        }
    }

    // Truncated tail: an object that never closed. Close it best-effort.
    if let Some(st) = obj_start {
        let mut frag = s[st..].to_string();
        if !frag.trim_end().ends_with('}') {
            frag.push('}');
        }
        if let Ok(v) = serde_json::from_str::<Value>(&frag) {
            if v.is_object() {
                out.push(v);
            }
        }
    }

    if out.is_empty() {
        None
    } else {
        Some(Value::Array(out))
    }
}

fn file_err_to_agent(e: FileError) -> AgentError {
    AgentError::Tool(e.to_string())
}

// ---------------------------------------------------------------------------
// Error builders
// ---------------------------------------------------------------------------

fn invalid(msg: impl Into<String>, path: &str) -> FileError {
    FileError::new(FileErrorCode::Invalid, msg.into()).with_path(path)
}

fn not_found(path: &str, idx: usize, total: usize, content: &str, old: &str) -> FileError {
    let head = if total == 1 {
        format!("Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines.")
    } else {
        format!("Could not find edits[{idx}] in {path}. The old text must match exactly including all whitespace and newlines.")
    };
    let hint = similar_snippet_hint(content, old);
    let body = if hint.is_empty() {
        head
    } else {
        format!("{head}\n{hint}")
    };
    FileError::new(FileErrorCode::NotFound, body).with_path(path)
}

fn duplicate(
    path: &str,
    idx: usize,
    total: usize,
    occurrences: usize,
    content: &str,
    old: &str,
) -> FileError {
    let head = if total == 1 {
        format!(
            "Found {occurrences} occurrences of the text in {path}. Pass expectedOccurrences={occurrences} to replace all of them, or include more surrounding context to make oldText unique."
        )
    } else {
        format!(
            "Found {occurrences} occurrences of edits[{idx}] in {path}. Pass expectedOccurrences={occurrences} to replace all of them, or include more surrounding context to make oldText unique."
        )
    };
    let body = format!("{head}\n{}", duplicate_match_context(content, old));
    FileError::new(FileErrorCode::Invalid, body).with_path(path)
}

fn duplicate_match_context(content: &str, old_text: &str) -> String {
    const MAX_MATCHES: usize = 5;
    const MAX_LINE_CHARS: usize = 200;
    let normalized = normalize_for_fuzzy_match(content);
    let needle = normalize_for_fuzzy_match(old_text);
    if needle.is_empty() {
        return String::new();
    }
    let mut line_starts = vec![0usize];
    line_starts.extend(normalized.match_indices('\n').map(|(i, _)| i + 1));
    let original_lines: Vec<&str> = content.split('\n').collect();
    let mut out = String::from(
        "\nMatching locations (line labels are diagnostic; do not include them in oldText):\n",
    );
    for (n, (offset, _)) in normalized.match_indices(&needle).enumerate() {
        if n == MAX_MATCHES {
            out.push_str("[More matches omitted; use read to inspect the intended region.]\n");
            break;
        }
        let line = line_starts.partition_point(|start| *start <= offset) - 1;
        out.push_str(&format!("Match {} at line {}:\n", n + 1, line + 1));
        let start = line.saturating_sub(1);
        let end = (line + 2).min(original_lines.len());
        for (i, text) in original_lines.iter().enumerate().take(end).skip(start) {
            let snippet: String = text.chars().take(MAX_LINE_CHARS).collect();
            let suffix = if text.chars().count() > MAX_LINE_CHARS {
                " [line truncated]"
            } else {
                ""
            };
            out.push_str(&format!("{}: {snippet}{suffix}\n", i + 1));
        }
    }
    out.push_str(
        "Read the intended region and either (a) include enough surrounding text to make oldText unique, or (b) pass expectedOccurrences=N to replace all N occurrences.",
    );
    out
}

fn similar_snippet_hint(content: &str, old_text: &str) -> String {
    const WINDOW: usize = 12;
    const MAX_LINE_CHARS: usize = 200;
    let old_lines: Vec<&str> = old_text
        .split('\n')
        .filter(|l| !normalize_for_fuzzy_match(l).trim().is_empty())
        .collect();
    if old_lines.is_empty() {
        return String::new();
    }
    let content_lines: Vec<&str> = content.split('\n').collect();
    if content_lines.is_empty() {
        return String::new();
    }

    let norm = |s: &str| normalize_for_fuzzy_match(s).trim().to_lowercase();
    let old_norm: Vec<String> = old_lines.iter().map(|l| norm(l)).collect();
    let content_norm: Vec<String> = content_lines.iter().map(|l| norm(l)).collect();

    let window = WINDOW.min(content_lines.len());
    let mut best_score: f32 = 0.0;
    let mut best_start: Option<usize> = None;
    if window > 0 {
        for start in 0..=content_lines.len() - window {
            let slice = &content_norm[start..start + window];
            let mut score = 0.0f32;
            for ol in &old_norm {
                if ol.is_empty() {
                    continue;
                }
                let mut best_line_sim = 0.0f32;
                for cl in slice {
                    if cl.is_empty() {
                        continue;
                    }
                    let s = substring_similarity(ol, cl);
                    if s > best_line_sim {
                        best_line_sim = s;
                    }
                }
                score += best_line_sim;
            }
            score /= old_norm.len() as f32;
            if score > best_score {
                best_score = score;
                best_start = Some(start);
            }
        }
    }

    let Some(start) = best_start else {
        return "No similar region found in the file — the file may have changed since you last read it. Re-read the file and rebuild the edit from the current content.".to_string();
    };

    let end = (start + window).min(content_lines.len());
    let mut out = String::from(
        "\nMost similar region (line numbers are diagnostic; do not include them in oldText):\n",
    );
    for (i, line) in content_lines[start..end].iter().enumerate() {
        let snippet: String = line.chars().take(MAX_LINE_CHARS).collect();
        let suffix = if line.chars().count() > MAX_LINE_CHARS {
            " [line truncated]"
        } else {
            ""
        };
        out.push_str(&format!("{}: {snippet}{suffix}\n", start + i + 1));
    }
    out.push_str(
        "Re-read the intended region and rebuild oldText to match the current file content exactly (including whitespace and any smart quotes / dashes).",
    );
    out
}

/// Cheap similarity in [0, 1] between a needle and a haystack line: the longest
/// common subsequence length, normalized by the needle length. Good enough to
/// rank "which of these lines looks most like the missing one?" without
/// pulling in a heavy edit-distance dependency.
fn substring_similarity(needle: &str, haystack: &str) -> f32 {
    if needle.is_empty() || haystack.is_empty() {
        return 0.0;
    }
    let n = needle.chars().count();
    let m = haystack.chars().count();
    // Cap the DP matrix so a pathological input can't blow up memory.
    if n.saturating_mul(m) > 4_000_000 {
        // Fall back to a substring-containment check on the haystack.
        if haystack.contains(needle) {
            return 1.0;
        }
        // Try the first 200 chars of the needle.
        let prefix: String = needle.chars().take(200).collect();
        if haystack.contains(&prefix) {
            return 0.5;
        }
        return 0.0;
    }
    let a: Vec<char> = needle.chars().collect();
    let b: Vec<char> = haystack.chars().collect();
    // Rolling two-row LCS DP.
    let mut prev = vec![0usize; m + 1];
    let mut cur = vec![0usize; m + 1];
    for i in 1..=n {
        for j in 1..=m {
            cur[j] = if a[i - 1] == b[j - 1] {
                prev[j - 1] + 1
            } else {
                prev[j].max(cur[j - 1])
            };
        }
        std::mem::swap(&mut prev, &mut cur);
        cur.iter_mut().for_each(|v| *v = 0);
    }
    let lcs = prev[m];
    lcs as f32 / n as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(path: &str, content: &str, edits: &[ReplaceEditJson]) -> Result<String, String> {
        let (bom, original) = strip_bom(content);
        let normalized = normalize_to_lf(original);
        let total = edits.len();
        let mut resolved = Vec::new();
        let mut notes = Vec::new();
        for (idx, e) in edits.iter().enumerate() {
            resolved.extend(
                resolve_edit(&normalized, e, idx, total, path, &mut notes)
                    .map_err(|e| e.to_string())?,
            );
        }
        resolved.sort_by_key(|r| r.start_byte);
        for pair in resolved.windows(2) {
            let prev = &pair[0];
            let cur = &pair[1];
            if prev.end_byte > cur.start_byte {
                return Err(format!(
                    "edits[{}] and edits[{}] overlap in {path}",
                    prev.edit_index, cur.edit_index
                ));
            }
        }
        let mut out = normalized.clone();
        for r in resolved.iter().rev() {
            out.replace_range(r.start_byte..r.end_byte, &r.new_text);
        }
        let _ = bom;
        Ok(out)
    }

    fn edit(old: &str, new: &str) -> ReplaceEditJson {
        ReplaceEditJson {
            old_text: Some(old.to_string()),
            new_text: new.to_string(),
            start_line: None,
            end_line: None,
            expected_occurrences: None,
        }
    }

    fn line_edit(start: Option<usize>, end: Option<usize>, old: Option<&str>, new: &str) -> ReplaceEditJson {
        ReplaceEditJson {
            old_text: old.map(|s| s.to_string()),
            new_text: new.to_string(),
            start_line: start,
            end_line: end,
            expected_occurrences: None,
        }
    }

    #[test]
    fn unique_text_match_replaces_once() {
        let r = apply("/x", "line1\nline2\nline3\n", &[edit("line2", "LINE2")]).unwrap();
        assert_eq!(r, "line1\nLINE2\nline3\n");
    }

    #[test]
    fn duplicate_without_expected_occurrences_errors() {
        let err = apply("/x", "dup\nmid\ndup\n", &[edit("dup", "x")]).unwrap_err();
        assert!(err.contains("Found 2 occurrences"), "err={err}");
        assert!(err.contains("Match 1 at line 1"), "err={err}");
        assert!(err.contains("Match 2 at line 3"), "err={err}");
        assert!(err.contains("expectedOccurrences=2"), "err={err}");
    }

    #[test]
    fn duplicate_with_matching_expected_occurrences_replaces_all() {
        let mut e = edit("dup", "x");
        e.expected_occurrences = Some(2);
        let r = apply("/x", "dup\nmid\ndup\n", &[e]).unwrap();
        assert_eq!(r, "x\nmid\nx\n");
    }

    #[test]
    fn duplicate_with_wrong_expected_occurrences_errors() {
        let mut e = edit("dup", "x");
        e.expected_occurrences = Some(3);
        let err = apply("/x", "dup\nmid\ndup\n", &[e]).unwrap_err();
        assert!(err.contains("expectedOccurrences=3"), "err={err}");
        assert!(err.contains("found 2 occurrence"), "err={err}");
    }

    #[test]
    fn not_found_reports_similar_region() {
        let err = apply("/x", "alpha\nbeta\ngamma\n", &[edit("betaX", "B")]).unwrap_err();
        assert!(err.contains("Could not find"), "err={err}");
        assert!(err.contains("Most similar region"), "err={err}");
        assert!(err.contains("beta"), "err={err}");
    }

    #[test]
    fn line_range_replaces_inclusive() {
        let e = line_edit(Some(2), Some(3), None, "new");
        let r = apply("/x", "a\nb\nc\nd\n", &[e]).unwrap();
        assert_eq!(r, "a\nnew\nd\n");
    }

    #[test]
    fn line_range_defaults_to_single_line() {
        let e = line_edit(Some(2), None, None, "new");
        let r = apply("/x", "a\nb\nc\n", &[e]).unwrap();
        assert_eq!(r, "a\nnew\nc\n");
    }

    #[test]
    fn line_range_with_wrong_sanity_check_errors() {
        let e = line_edit(Some(2), Some(2), Some("not-there"), "new");
        let err = apply("/x", "a\nb\nc\n", &[e]).unwrap_err();
        assert!(err.contains("sanity check failed"), "err={err}");
        assert!(err.contains("b"), "err={err}");
    }

    #[test]
    fn line_range_with_matching_sanity_check_passes() {
        let e = line_edit(Some(2), Some(2), Some("b"), "new");
        let r = apply("/x", "a\nb\nc\n", &[e]).unwrap();
        assert_eq!(r, "a\nnew\nc\n");
    }

    #[test]
    fn line_range_out_of_range_errors() {
        let e = line_edit(Some(99), None, None, "new");
        let err = apply("/x", "a\nb\nc\n", &[e]).unwrap_err();
        assert!(err.contains("out of range"), "err={err}");
    }

    #[test]
    fn empty_old_text_errors() {
        let err = apply("/x", "a\nb\n", &[edit("", "x")]).unwrap_err();
        assert!(err.contains("must not be empty"), "err={err}");
    }

    #[test]
    fn overlapping_edits_error() {
        let r = apply(
            "/x",
            "overlap region here\n",
            &[edit("overlap region", "A"), edit("region here", "B")],
        )
        .unwrap_err();
        assert!(r.contains("overlap"), "err={r}");
    }

    #[test]
    fn multiple_edits_apply_atomically() {
        let r = apply(
            "/x",
            "one\ntwo\nthree\n",
            &[edit("one", "1"), edit("three", "3")],
        )
        .unwrap();
        assert_eq!(r, "1\ntwo\n3\n");
    }

    #[test]
    fn deletion_via_empty_new_text() {
        let r = apply("/x", "a\nb\nc\n", &[edit("b\n", "")]).unwrap();
        assert_eq!(r, "a\nc\n");
    }

    #[test]
    fn strip_bom_preserves_bom_in_output() {
        let (bom, rest) = strip_bom("\u{FEFF}hello");
        assert_eq!(bom, "\u{FEFF}");
        assert_eq!(rest, "hello");
        let (bom2, rest2) = strip_bom("hello");
        assert_eq!(bom2, "");
        assert_eq!(rest2, "hello");
    }

    #[test]
    fn detect_line_ending_prefers_crlf_when_first() {
        assert_eq!(detect_line_ending("a\r\nb\nc"), "\r\n");
        assert_eq!(detect_line_ending("a\nb\r\nc"), "\n");
    }

    #[test]
    fn diff_string_shows_replaced_lines() {
        let d = generate_diff_string("keep\nold one\nold two\nkeep\n", "keep\nnew\nkeep\n", 4);
        assert_eq!(d.diff, " 1 keep\n-2 old one\n-3 old two\n+2 new\n 4 keep");
        assert_eq!(d.first_changed_line, Some(2));
    }

    #[test]
    fn generate_unified_patch_has_headers() {
        let p = generate_unified_patch("/x", "a\nb\n", "a\nB\n");
        assert!(p.contains("--- /x"));
        assert!(p.contains("+++ /x"));
        assert!(p.contains("-b"));
        assert!(p.contains("+B"));
    }

    #[test]
    fn flat_root_line_range_args_are_normalized() {
        let raw = serde_json::json!({
            "path": "src/lib.rs",
            "startLine": "2",
            "endLine": "3",
            "newText": "NEW"
        });
        let input: EditInput = serde_json::from_value(prepare_edit_arguments(raw)).unwrap();
        assert_eq!(input.edits.len(), 1);
        assert_eq!(input.edits[0].start_line, Some(2));
        assert_eq!(input.edits[0].end_line, Some(3));
        assert_eq!(apply("/x", "a\nb\nc\nd\n", &input.edits).unwrap(), "a\nNEW\nd\n");
    }

    #[test]
    fn flat_root_text_args_are_normalized() {
        let raw = serde_json::json!({ "path": "x", "oldText": "b", "newText": "B" });
        let input: EditInput = serde_json::from_value(prepare_edit_arguments(raw)).unwrap();
        assert_eq!(input.edits.len(), 1);
        assert_eq!(apply("/x", "a\nb\nc\n", &input.edits).unwrap(), "a\nB\nc\n");
    }

    #[test]
    fn stringified_edits_with_trailing_junk_is_repaired() {
        let raw = serde_json::json!({
            "path": "x",
            "edits": "[{\"oldText\": \"b\", \"newText\": \"B\"}]}"
        });
        let input: EditInput = serde_json::from_value(prepare_edit_arguments(raw)).unwrap();
        assert_eq!(input.edits.len(), 1);
        assert_eq!(input.edits[0].old_text.as_deref(), Some("b"));
        assert_eq!(apply("/x", "a\nb\nc\n", &input.edits).unwrap(), "a\nB\nc\n");
    }

    #[test]
    fn stringified_edits_missing_object_close_is_repaired() {
        let raw = serde_json::json!({
            "path": "x",
            "edits": "[{\"oldText\": \"b\", \"newText\": \"B\"}"
        });
        let input: EditInput = serde_json::from_value(prepare_edit_arguments(raw)).unwrap();
        assert_eq!(input.edits.len(), 1);
        assert_eq!(apply("/x", "a\nb\nc\n", &input.edits).unwrap(), "a\nB\nc\n");
    }

    // Real failure from a session: the model stringified the edits array but
    // left a raw newline inside the (huge) newText value, then truncated the
    // tail (no closing `"` / `}` / `]`). Whole-string parse fails on the raw
    // control char. The repair must escape the newline and close the tail.
    #[test]
    fn stringified_edits_with_raw_newline_and_truncated_tail_is_repaired() {
        let raw = serde_json::json!({
            "path": "x",
            // note the literal \n inside the string value + missing closers
            "edits": "[{\"newText\": \"REPLACED(key = \\\"x\\\",\n    MORE(key = \\\"y\\\")"
        });
        let input: EditInput = serde_json::from_value(prepare_edit_arguments(raw)).unwrap();
        assert_eq!(input.edits.len(), 1);
        let new_text = &input.edits[0].new_text;
        // The raw newline became a real one in the recovered value.
        assert!(
            new_text.contains("REPLACED") && new_text.contains("MORE"),
            "recovered newText should keep its content: {new_text:?}"
        );
    }

    // Second real failure: the model emitted two edits but wrote the array's
    // `]` where the first object's `}` belongs (`...);"], {"newText": ...`),
    // which breaks whole-string parsing mid-array. The per-element scanner must
    // recover the leading well-formed edit.
    #[test]
    fn stringified_edits_with_misplaced_array_close_is_repaired() {
        let raw = serde_json::json!({
            "path": "x",
            "edits": "[{\"oldText\": \"a\", \"newText\": \"A\"], {\"oldText\": \"b\", \"newText\": \"B\"}]"
        });
        let input: EditInput = serde_json::from_value(prepare_edit_arguments(raw)).unwrap();
        assert!(input.edits.len() >= 1, "should recover at least the first edit");
        assert_eq!(input.edits[0].old_text.as_deref(), Some("a"));
        assert_eq!(apply("/x", "a\nb\nc\n", &input.edits).unwrap(), "A\nb\nc\n");
    }

    #[test]
    fn root_fields_do_not_duplicate_a_valid_edits_array() {
        let raw = serde_json::json!({
            "path": "x",
            "edits": [{ "startLine": 2, "endLine": 3, "newText": "NEW" }],
            "startLine": 9,
            "endLine": 10,
            "newText": "IGNORED"
        });
        let input: EditInput = serde_json::from_value(prepare_edit_arguments(raw)).unwrap();
        assert_eq!(input.edits.len(), 1);
        assert_eq!(input.edits[0].new_text, "NEW");
    }

    #[test]
    fn end_line_past_eof_is_clamped_with_a_note() {
        let edit = line_edit(Some(2), Some(99), None, "NEW");
        let mut notes = Vec::new();
        let resolved = resolve_edit("a\nb\nc\n", &edit, 0, 1, "/x", &mut notes).unwrap();
        assert_eq!(resolved.len(), 1);
        assert!(notes[0].contains("超出文件末尾"), "notes={notes:?}");
    }

    #[test]
    fn start_line_past_eof_still_errors() {
        let err = apply("/x", "a\nb\n", &[line_edit(Some(99), Some(100), None, "NEW")]).unwrap_err();
        assert!(err.contains("out of range"), "err={err}");
    }
}



