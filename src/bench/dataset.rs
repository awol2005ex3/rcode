//! Import an `.xlsx` benchmark dataset into the workspace DB.
//!
//! The first worksheet must contain a header row with (at least) a 提示词 /
//! prompt column; expected / name / judge / note columns are optional. Header
//! aliases are matched case-insensitively so both Chinese and English headers
//! work. Unknown columns are ignored, which lets users keep their own notes.

use anyhow::{anyhow, bail, Context, Result};
use calamine::{Data, Reader, Xlsx};

use crate::store::{BenchCaseDraft, WorkspaceDb};

/// Parse the uploaded xlsx bytes into case drafts.
pub fn parse_xlsx(bytes: &[u8]) -> Result<Vec<BenchCaseDraft>> {
    let mut reader = Xlsx::new(std::io::Cursor::new(bytes))
        .map_err(|e| anyhow!("不是有效的 .xlsx 文件：{e}"))?;
    let range = reader
        .worksheet_range_at(0)
        .transpose()
        .context("读取第一个工作表失败")?
        .ok_or_else(|| anyhow!("文件中没有工作表"))?;

    let rows: Vec<Vec<String>> = range
        .rows()
        .map(|row| row.iter().map(cell_str).collect())
        .collect();
    if rows.is_empty() {
        bail!("工作表为空");
    }

    // Locate the header row: the first row that contains a prompt-like cell.
    let header_idx = rows
        .iter()
        .position(|row| row.iter().any(|c| is_header(c, &["提示词", "prompt", "输入", "问题"])))
        .ok_or_else(|| anyhow!("未找到表头行：需要包含「提示词」列"))?;
    let header = &rows[header_idx];
    let col = |names: &[&str]| -> Option<usize> {
        header.iter().position(|c| names.iter().any(|n| is_header(c, &[n])))
    };
    let c_name = col(&["名称", "用例", "用例名", "name", "case"]);
    let c_prompt = col(&["提示词", "prompt", "输入", "问题"])
        .ok_or_else(|| anyhow!("缺少「提示词」列"))?;
    let c_expected = col(&["期望", "期望结果", "预期", "expected"]);
    let c_judge = col(&["判分", "判分方式", "judge"]);
    let c_note = col(&["备注", "说明", "note"]);

    let mut cases = Vec::new();
    for (i, row) in rows.iter().enumerate().skip(header_idx + 1) {
        let prompt = cell_at(row, Some(c_prompt)).trim().to_string();
        if prompt.is_empty() {
            continue; // blank filler row
        }
        let name = {
            let n = cell_at(row, c_name).trim().to_string();
            if n.is_empty() { format!("用例 {}", cases.len() + 1) } else { n }
        };
        let expected = cell_at(row, c_expected).trim().to_string();
        let judge = normalize_judge(&cell_at(row, c_judge), &expected);
        cases.push(BenchCaseDraft {
            name,
            prompt,
            expected,
            judge,
            note: cell_at(row, c_note).trim().to_string(),
            seq: i as i64,
        });
    }
    if cases.is_empty() {
        bail!("表头之后没有任何含提示词的行");
    }
    Ok(cases)
}

fn cell_at(row: &[String], idx: Option<usize>) -> String {
    idx.and_then(|i| row.get(i).cloned()).unwrap_or_default()
}

fn is_header(cell: &str, names: &[&str]) -> bool {
    let c = cell.trim().to_lowercase();
    names.iter().any(|n| c == *n || c.starts_with(&format!("{n}(")))
}

/// Accept common spellings; fall back to `contains` when an expectation is
/// present and `manual` when it is not.
pub fn normalize_judge(raw: &str, expected: &str) -> String {
    let j = raw.trim().to_lowercase();
    match j.as_str() {
        "contains" | "包含" | "包含匹配" | "关键字" => "contains".into(),
        "regex" | "正则" | "正则匹配" => "regex".into(),
        "exact" | "精确" | "精确匹配" | "全等" => "exact".into(),
        "manual" | "人工" | "人工判分" => "manual".into(),
        _ => {
            if expected.trim().is_empty() {
                "manual".into()
            } else {
                "contains".into()
            }
        }
    }
}

fn cell_str(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Float(f) => trim_float(*f),
        Data::Int(i) => i.to_string(),
        Data::Bool(b) => b.to_string(),
        Data::DateTime(dt) => dt.to_string(),
        Data::DateTimeIso(s) => s.clone(),
        Data::DurationIso(s) => s.clone(),
        Data::Error(e) => e.to_string(),
    }
}

fn trim_float(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{}", f as i64)
    } else {
        f.to_string()
    }
}

/// Persist a parsed dataset together with its cases.
pub fn import(db: &WorkspaceDb, name: &str, source_file: &str, cases: Vec<BenchCaseDraft>) -> Result<String> {
    db.bench_dataset_create(name, source_file, &cases)
}
