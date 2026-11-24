//! Local reimplementations of rpi-tools' `edit_diff` helpers.
//!
//! rpi-tools exposes its edit-diff module privately, so rcode keeps a local
//! copy. Behaviour is byte-identical to rpi's, so diffs / patches emitted by
//! the `edit` tool look the same whether they came from rpi or from here.

use similar::{udiff::unified_diff, Algorithm, TextDiff};
use unicode_normalization::UnicodeNormalization;

pub(crate) const BOM: &str = "\u{FEFF}";

pub(crate) fn strip_bom(content: &str) -> (&'static str, &str) {
    if let Some(rest) = content.strip_prefix(BOM) {
        (BOM, rest)
    } else {
        ("", content)
    }
}

pub(crate) fn detect_line_ending(content: &str) -> &'static str {
    let first_crlf = content.find("\r\n");
    let first_lf = content.find('\n');
    match (first_crlf, first_lf) {
        (Some(crlf), Some(lf)) if crlf <= lf => "\r\n",
        _ => "\n",
    }
}

pub(crate) fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

pub(crate) fn restore_line_endings(text: &str, ending: &str) -> String {
    if ending == "\r\n" {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

pub(crate) fn normalize_for_fuzzy_match(text: &str) -> String {
    let nfkc: String = text.nfkc().collect();
    let trimmed: String = nfkc
        .split('\n')
        .map(|line| line.trim_end())
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = String::with_capacity(trimmed.len());
    for c in trimmed.chars() {
        match c {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => out.push('\''),
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => out.push('"'),
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => out.push('-'),
            '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
            | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
            | '\u{3000}' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn find_all_matches(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let mut from = 0usize;
    while let Some(rel) = haystack[from..].find(needle) {
        let abs = from + rel;
        out.push((abs, abs + needle.len()));
        from = abs + needle.len();
    }
    out
}

pub(crate) fn line_start_offset(content: &str, target: usize) -> Option<usize> {
    if target == 0 {
        return None;
    }
    let mut line: usize = 1;
    let mut offset: usize = 0;
    for ch in content.chars() {
        if line == target {
            return Some(offset);
        }
        offset += ch.len_utf8();
        if ch == '\n' {
            line += 1;
        }
    }
    if line == target {
        Some(offset)
    } else {
        None
    }
}

pub(crate) fn total_lines(content: &str) -> usize {
    content.split('\n').count()
}

pub(crate) fn line_range(
    content: &str,
    start_line: usize,
    end_line: usize,
) -> Result<(usize, usize), String> {
    let total = total_lines(content);
    if start_line > total {
        return Err(format!(
            "startLine {start_line} is out of range — file has {total} line(s)."
        ));
    }
    if end_line > total {
        return Err(format!(
            "endLine {end_line} is out of range — file has {total} line(s)."
        ));
    }
    let start = line_start_offset(content, start_line)
        .ok_or_else(|| format!("startLine {start_line} could not be located."))?;
    // `end` is the end of `end_line`'s content (exclusive of its trailing
    // newline), so replacing [start..end] swaps the line text but preserves the
    // file's structure. When the caller wants to delete entire lines they can
    // pass newText="" — the newline stays, leaving an empty line.
    let end_line_start = line_start_offset(content, end_line)
        .ok_or_else(|| format!("endLine {end_line} could not be located."))?;
    let rest = &content[end_line_start..];
    let end = end_line_start + rest.find('\n').unwrap_or(rest.len());
    if end < start {
        return Err(format!(
            "endLine {end_line} resolved before startLine {start_line}."
        ));
    }
    Ok((start, end))
}

pub(crate) fn preview_region(region: &str) -> String {
    let mut lines: Vec<&str> = region.split('\n').collect();
    if lines.last().map(|s| s.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    const MAX_PREVIEW_LINES: usize = 20;
    const MAX_LINE_CHARS: usize = 200;
    let mut out = String::new();
    let skip = lines.len().saturating_sub(MAX_PREVIEW_LINES);
    if skip > 0 {
        out.push_str(&format!("  ... ({skip} more line(s) above) ...\n"));
    }
    for line in lines.iter().skip(skip) {
        let snippet: String = line.chars().take(MAX_LINE_CHARS).collect();
        let suffix = if line.chars().count() > MAX_LINE_CHARS {
            " [line truncated]"
        } else {
            ""
        };
        out.push_str(&format!("  {snippet}{suffix}\n"));
    }
    out
}

pub(crate) struct DiffResult {
    pub diff: String,
    pub first_changed_line: Option<usize>,
}

pub(crate) fn generate_unified_patch(path: &str, old_content: &str, new_content: &str) -> String {
    unified_diff(
        Algorithm::Myers,
        old_content,
        new_content,
        4,
        Some((path, path)),
    )
}

/// A display-oriented diff with line-number prefixes and a context window.
/// Byte-identical to rpi's `generate_diff_string`, so the tool card and the
/// diff payload emitted by `GuardedTool` look the same as before.
pub(crate) fn generate_diff_string(
    old_content: &str,
    new_content: &str,
    context_lines: usize,
) -> DiffResult {
    let parts = TextDiff::from_lines(old_content, new_content);
    let ops: Vec<_> = parts.ops().to_vec();
    let old_lines: Vec<&str> = old_content.split('\n').collect();
    let new_lines: Vec<&str> = new_content.split('\n').collect();
    let max_line_num = old_lines.len().max(new_lines.len());
    let line_num_width = max_line_num.to_string().len();

    let mut out: Vec<String> = Vec::new();
    let mut old_line_num = 1usize;
    let mut new_line_num = 1usize;
    let mut last_was_change = false;
    let mut first_changed_line: Option<usize> = None;

    for (i, op) in ops.iter().enumerate() {
        let tag = op.tag();
        let mut raw: Vec<&str> = match tag {
            similar::DiffTag::Equal | similar::DiffTag::Delete => {
                old_lines[op.old_range().start..op.old_range().end].to_vec()
            }
            _ => new_lines[op.new_range().start..op.new_range().end].to_vec(),
        };
        if raw.last().map(|s| s.is_empty()).unwrap_or(false) {
            raw.pop();
        }
        let raw_len = raw.len();
        let is_added = matches!(tag, similar::DiffTag::Insert | similar::DiffTag::Replace);
        let is_removed = matches!(tag, similar::DiffTag::Delete | similar::DiffTag::Replace);

        if is_added || is_removed {
            if first_changed_line.is_none() {
                first_changed_line = Some(new_line_num);
            }
            if is_removed {
                let mut removed = &old_lines[op.old_range().start..op.old_range().end];
                if removed.last().is_some_and(|s| s.is_empty()) {
                    removed = &removed[..removed.len() - 1];
                }
                for line in removed {
                    out.push(format!(
                        "-{:>width$} {}",
                        old_line_num, line, width = line_num_width
                    ));
                    old_line_num += 1;
                }
            }
            if is_added {
                for line in &raw {
                    out.push(format!(
                        "+{:>width$} {}",
                        new_line_num, line, width = line_num_width
                    ));
                    new_line_num += 1;
                }
            }
            last_was_change = true;
            let _ = i;
        } else {
            let next_is_change = i + 1 < ops.len()
                && matches!(
                    ops[i + 1].tag(),
                    similar::DiffTag::Insert | similar::DiffTag::Delete | similar::DiffTag::Replace
                );
            let has_leading_change = last_was_change;
            let has_trailing_change = next_is_change;

            if has_leading_change && has_trailing_change {
                if raw_len <= context_lines * 2 {
                    for line in &raw {
                        out.push(format!(
                            " {:>width$} {}",
                            old_line_num, line, width = line_num_width
                        ));
                        old_line_num += 1;
                        new_line_num += 1;
                    }
                } else {
                    let leading = &raw[..context_lines];
                    let trailing = &raw[raw_len - context_lines..];
                    let skipped = raw_len - leading.len() - trailing.len();
                    for line in leading {
                        out.push(format!(
                            " {:>width$} {}",
                            old_line_num, line, width = line_num_width
                        ));
                        old_line_num += 1;
                        new_line_num += 1;
                    }
                    out.push(format!(" {:>width$} ...", "", width = line_num_width));
                    old_line_num += skipped;
                    new_line_num += skipped;
                    for line in trailing {
                        out.push(format!(
                            " {:>width$} {}",
                            old_line_num, line, width = line_num_width
                        ));
                        old_line_num += 1;
                        new_line_num += 1;
                    }
                }
            } else if has_leading_change {
                let shown = if raw_len <= context_lines {
                    &raw[..]
                } else {
                    &raw[..context_lines]
                };
                let skipped = raw_len - shown.len();
                for line in shown {
                    out.push(format!(
                        " {:>width$} {}",
                        old_line_num, line, width = line_num_width
                    ));
                    old_line_num += 1;
                    new_line_num += 1;
                }
                if skipped > 0 {
                    out.push(format!(" {:>width$} ...", "", width = line_num_width));
                    old_line_num += skipped;
                    new_line_num += skipped;
                }
            } else if has_trailing_change {
                let skipped = raw_len.saturating_sub(context_lines);
                if skipped > 0 {
                    out.push(format!(" {:>width$} ...", "", width = line_num_width));
                    old_line_num += skipped;
                    new_line_num += skipped;
                }
                for line in &raw[skipped..] {
                    out.push(format!(
                        " {:>width$} {}",
                        old_line_num, line, width = line_num_width
                    ));
                    old_line_num += 1;
                    new_line_num += 1;
                }
            } else {
                old_line_num += raw_len;
                new_line_num += raw_len;
            }
            last_was_change = false;
        }
    }

    DiffResult {
        diff: out.join("\n"),
        first_changed_line,
    }
}
