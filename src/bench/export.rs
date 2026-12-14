//! Styled `.xlsx` reports for benchmark runs, built with rust_xlsxwriter.
//!
//! Single-run report: an overview sheet (configuration + capability snapshot +
//! score summary) and a detail sheet (one row per case). Comparison report: a
//! matrix sheet with one column per run plus a per-run overview block.
//!
//! The store keeps case ids only, so the API layer joins each result with its
//! display name and expectation before handing rows over (`ReportRow`).

use anyhow::Result;
use rust_xlsxwriter::{Format, FormatBorder, Workbook, Worksheet};
use serde_json::Value;

use crate::store::{BenchResultRow, BenchRun};

/// One joined result line ready for the report. Public so the API layer can
/// build these from dataset cases + stored results.
pub struct ReportRow {
    pub result: BenchResultRow,
    pub case_name: String,
    pub expected: String,
}

fn f_header() -> Format {
    Format::new()
        .set_bold()
        .set_font_color("#FFFFFF")
        .set_background_color("#4472C4")
        .set_border(FormatBorder::Thin)
        .set_text_wrap()
}
fn f_wrap() -> Format {
    Format::new().set_text_wrap().set_border(FormatBorder::Thin)
}
fn f_pass() -> Format {
    Format::new().set_text_wrap().set_border(FormatBorder::Thin).set_font_color("#107C41").set_bold()
}
fn f_fail() -> Format {
    Format::new().set_text_wrap().set_border(FormatBorder::Thin).set_font_color("#C00000").set_bold()
}
fn f_pending() -> Format {
    Format::new().set_text_wrap().set_border(FormatBorder::Thin).set_font_color("#B36B00").set_bold()
}
fn f_label() -> Format {
    Format::new().set_bold().set_border(FormatBorder::Thin).set_background_color("#D9E1F2")
}
fn f_title() -> Format {
    Format::new().set_bold().set_font_size(14)
}

fn passed_cell(r: &BenchResultRow) -> (&'static str, Format) {
    match r.passed {
        Some(1) => ("通过", f_pass()),
        Some(0) => ("未通过", f_fail()),
        _ => ("待人工", f_pending()),
    }
}

fn put_label_value(ws: &mut Worksheet, row: u32, label: &str, value: &str) {
    let (label_f, wrap_f) = (f_label(), f_wrap());
    let _ = ws.write_string(row, 0, label);
    let _ = ws.set_cell_format(row, 0, &label_f);
    let _ = ws.write_string(row, 1, value);
    let _ = ws.set_cell_format(row, 1, &wrap_f);
}

fn cfg_get(cfg: &Value, key: &str) -> String {
    cfg.get(key).and_then(|v| v.as_str()).unwrap_or("-").to_string()
}

fn json_join(caps: &Value, key: &str) -> String {
    let items: Vec<String> = caps
        .get(key)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    if items.is_empty() {
        "（无）".into()
    } else {
        items.join("、")
    }
}

fn run_status_text(status: &str) -> &'static str {
    match status {
        "running" => "执行中",
        "done" => "已完成",
        "error" => "异常终止",
        _ => "未知",
    }
}

fn judge_text(j: &str) -> &'static str {
    match j {
        "contains" => "包含",
        "regex" => "正则",
        "exact" => "精确",
        _ => "人工",
    }
}

fn detail_text(r: &BenchResultRow) -> String {
    if r.manual_note.is_empty() {
        r.detail.clone()
    } else {
        format!("{}（人工：{}）", r.detail, r.manual_note)
    }
}

fn abbreviate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("…（已截断）");
    }
    out
}

fn summary_values(run: &BenchRun, cfg: &Value, caps: &Value) -> Vec<(String, String)> {
    let pending = (run.done - run.passed - run.failed).max(0);
    let mut v = vec![
        ("状态".to_string(), run_status_text(&run.status).to_string()),
        ("数据集".to_string(), run.dataset_name.clone()),
        ("模型".to_string(), model_name_of(cfg)),
        ("模型ID".to_string(), cfg_get(cfg, "model")),
        ("角色".to_string(), cfg_get(cfg, "role")),
        ("Provider".to_string(), cfg_get(cfg, "provider")),
        ("版本变体".to_string(), {
            let v = cfg_get(cfg, "variant_label");
            if v == "-" { "当前版本".to_string() } else { v }
        }),
        ("已启用技能".to_string(), version_list(caps, "skills_detail", "skills")),
        ("已启用 MCP".to_string(), version_list(caps, "mcp_detail", "mcp_servers")),
        ("用例总数".to_string(), run.total.to_string()),
        ("已执行".to_string(), run.done.to_string()),
        ("通过".to_string(), run.passed.to_string()),
        ("未通过".to_string(), run.failed.to_string()),
        ("待人工".to_string(), pending.to_string()),
    ];
    if run.done > 0 {
        let rate = run.passed as f64 / run.done as f64 * 100.0;
        v.push(("通过率（按已执行）".to_string(), format!("{rate:.1}%")));
    }
    if !run.error.is_empty() {
        v.push(("错误".to_string(), run.error.clone()));
    }
    v
}

/// `git v2、fs（文件）` from the versioned snapshot, falling back to the plain
/// name list for runs recorded before versions were tracked.
fn version_list(caps: &Value, detail_key: &str, plain_key: &str) -> String {
    let Some(items) = caps.get(detail_key).and_then(|v| v.as_array()) else {
        return json_join(caps, plain_key);
    };
    if items.is_empty() {
        return "（无）".into();
    }
    let parts: Vec<String> = items
        .iter()
        .map(|it| {
            let name = it.get("name").and_then(|v| v.as_str()).unwrap_or("?");
            match it.get("version").and_then(|v| v.as_i64()).unwrap_or(0) {
                0 => name.to_string(),
                n => format!("{name} v{n}"),
            }
        })
        .collect();
    parts.join("、")
}

/// Column header: run name plus the version variant when one was pinned.
fn column_title(run: &BenchRun) -> String {
    let cfg = run_cfg(run);
    let variant = cfg_get(&cfg, "variant_label");
    if variant == "-" || variant.is_empty() {
        run.name.clone()
    } else {
        format!("{} [{}]", run.name, variant)
    }
}

/// Changed (label, base value, other value) triples between two runs:
/// model, and every skill / MCP whose version (or load state) differs.
fn config_diff(base: &BenchRun, other: &BenchRun) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let (bc, oc) = (run_cfg(base), run_cfg(other));
    if cfg_get(&bc, "model") != cfg_get(&oc, "model") {
        out.push(("模型".into(), model_name_of(&bc), model_name_of(&oc)));
    }
    if cfg_get(&bc, "role") != cfg_get(&oc, "role") {
        out.push(("角色".into(), cfg_get(&bc, "role"), cfg_get(&oc, "role")));
    }
    let (bcap, ocap) = (
        serde_json::from_str(&base.capabilities_json).unwrap_or(Value::Null),
        serde_json::from_str(&other.capabilities_json).unwrap_or(Value::Null),
    );
    for (label, key) in [("技能", "skills_detail"), ("MCP", "mcp_detail")] {
        let mut names: Vec<String> = Vec::new();
        for caps in [&bcap, &ocap] {
            for it in caps.get(key).and_then(|v| v.as_array()).cloned().unwrap_or_default() {
                if let Some(n) = it.get("name").and_then(|v| v.as_str()) {
                    if !names.iter().any(|x| x == n) {
                        names.push(n.to_string());
                    }
                }
            }
        }
        names.sort();
        for name in names {
            let get = |caps: &Value| -> Option<String> {
                caps.get(key)
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.iter().find(|x| x.get("name").and_then(|v| v.as_str()) == Some(name.as_str())))
                    .map(|it| match it.get("version").and_then(|v| v.as_i64()).unwrap_or(0) {
                        0 => "已加载（无版本）".to_string(),
                        n => format!("v{n}"),
                    })
            };
            let (a, b) = (get(&bcap), get(&ocap));
            if a != b {
                out.push((
                    format!("{label} {name}"),
                    a.unwrap_or_else(|| "未加载".into()),
                    b.unwrap_or_else(|| "未加载".into()),
                ));
            }
        }
    }
    out
}

/// Human label for the model: registry display name when recorded, else the
/// provider model id.
fn model_name_of(cfg: &Value) -> String {
    cfg.get("model_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| cfg_get(cfg, "model"))
}

fn run_cfg(run: &BenchRun) -> Value {
    serde_json::from_str(&run.config_json).unwrap_or(Value::Null)
}

fn t_dur(rows: &[ReportRow]) -> f64 {
    rows.iter().map(|r| r.result.duration_ms as f64).sum()
}

/// Token / latency rows appended to a single run's overview.
fn usage_summary(rows: &[ReportRow]) -> Vec<(String, String)> {
    if rows.is_empty() {
        return Vec::new();
    }
    let t = usage_totals(rows);
    let n = rows.len() as i64;
    let out = vec![
        ("总 tokens".to_string(), if t.5 == 0 { "（接口未返回用量）".into() } else { t.2.to_string() }),
        ("输入 / 输出 tokens".to_string(), format!("{} / {}", t.0, t.1)),
        ("平均 tokens / 用例".to_string(), (t.2 / n).to_string()),
        ("平均耗时 / 用例".to_string(), format!("{:.1}s", t.3 as f64 / n as f64 / 1000.0)),
        ("工具调用总数".to_string(), t.4.to_string()),
        ("返回用量统计的用例".to_string(), format!("{} / {n}", t.5)),
    ];
    out
}

/// Aggregate token / latency statistics over a run's result rows.
fn usage_totals(rows: &[ReportRow]) -> (i64, i64, i64, i64, i64, i64) {
    let mut t = (0i64, 0i64, 0i64, 0i64, 0i64, 0i64); // in, out, total, dur, tools, reported
    for row in rows {
        let u = &row.result.usage;
        t.0 += u.input_tokens;
        t.1 += u.output_tokens;
        t.2 += u.total_tokens;
        t.3 += row.result.duration_ms;
        t.4 += u.tool_calls;
        if u.reported {
            t.5 += 1;
        }
    }
    t
}

/// Render one run as a two-sheet workbook (概览 + 明细).
pub fn run_report(run: &BenchRun, rows: &[ReportRow]) -> Result<Vec<u8>> {
    let mut wb = Workbook::new();

    let overview = wb.add_worksheet().set_name("概览")?;
    overview.set_column_width(0, 22)?;
    overview.set_column_width(1, 90)?;
    let cfg: Value = serde_json::from_str(&run.config_json).unwrap_or(Value::Null);
    let caps: Value = serde_json::from_str(&run.capabilities_json).unwrap_or(Value::Null);
    let _ = overview.write_string(0, 0, format!("基准评测：{}", run.name));
    let _ = overview.set_cell_format(0, 0, &f_title());
    let base = summary_values(run, &cfg, &caps);
    let mut line = 2u32;
    for (label, value) in base {
        put_label_value(overview, line, &label, &value);
        line += 1;
    }
    for (label, value) in usage_summary(rows) {
        put_label_value(overview, line, &label, &value);
        line += 1;
    }

    let model_label = model_name_of(&cfg);
    let detail = wb.add_worksheet().set_name("明细")?;
    for (col, w) in [(0u16, 6.), (1, 24.), (2, 18.), (3, 10.), (4, 10.), (5, 12.), (6, 40.), (7, 40.), (8, 50.)] {
        detail.set_column_width(col, w)?;
    }
    let headers = ["序号", "用例", "模型", "会话ID", "判分方式", "结果", "耗时(ms)",
                   "输入tokens", "输出tokens", "总tokens", "工具调用", "判分详情", "期望", "回答摘录"];
    for (c, text) in headers.iter().enumerate() {
        let _ = detail.write_string(0, c as u16, *text);
        let _ = detail.set_cell_format(0, c as u16, &f_header());
    }
    for (i, row) in rows.iter().enumerate() {
        let r = &row.result;
        let line = (i + 1) as u32;
        let _ = detail.write_number(line, 0, (i + 1) as f64);
        let _ = detail.write_string(line, 1, &row.case_name);
        let _ = detail.write_string(line, 2, &model_label);
        let _ = detail.write_string(line, 3, &r.session_id);
        let _ = detail.write_string(line, 4, judge_text(&r.judge));
        let (text, fmt) = passed_cell(r);
        let _ = detail.write_string(line, 5, text);
        let _ = detail.set_cell_format(line, 5, &fmt);
        let _ = detail.write_number(line, 6, r.duration_ms as f64);
        let u = &r.usage;
        let _ = detail.write_number(line, 7, u.input_tokens as f64);
        let _ = detail.write_number(line, 8, u.output_tokens as f64);
        let _ = detail.write_number(line, 9, u.total_tokens as f64);
        let _ = detail.write_number(line, 10, u.tool_calls as f64);
        let _ = detail.write_string(line, 11, detail_text(r));
        let _ = detail.write_string(line, 12, &row.expected);
        let _ = detail.write_string(line, 13, abbreviate(&r.answer, 500));
        for c in [1u16, 2, 3, 4, 11, 12, 13] {
            let _ = detail.set_cell_format(line, c, &f_wrap());
        }
    }
    let _ = detail.set_freeze_panes(1, 0);

    Ok(wb.save_to_buffer()?)
}

/// Comparison of several runs: a matrix sheet plus one overview block per run.
pub fn compare_report(runs: &[(BenchRun, Vec<ReportRow>)]) -> Result<Vec<u8>> {
    let mut wb = Workbook::new();

    let matrix = wb.add_worksheet().set_name("对比")?;
    matrix.set_column_width(0, 28)?;
    for i in 0..runs.len() {
        matrix.set_column_width(1 + i as u16, 18)?;
    }
    let _ = matrix.write_string(0, 0, "用例");
    let _ = matrix.set_cell_format(0, 0, &f_header());
    for (i, (run, _)) in runs.iter().enumerate() {
        let _ = matrix.write_string(0, 1 + i as u16, &column_title(run));
        let _ = matrix.set_cell_format(0, 1 + i as u16, &f_header());
    }
    let mut names: Vec<String> = Vec::new();
    for (_, rows) in runs {
        for row in rows {
            if !names.contains(&row.case_name) {
                names.push(row.case_name.clone());
            }
        }
    }
    for (ri, name) in names.iter().enumerate() {
        let line = (ri + 1) as u32;
        let _ = matrix.write_string(line, 0, name);
        let _ = matrix.set_cell_format(line, 0, &f_wrap());
        for (ci, (_, rows)) in runs.iter().enumerate() {
            let cell = rows
                .iter()
                .find(|row| &row.case_name == name)
                .map(|row| passed_cell(&row.result).0.to_string())
                .unwrap_or_else(|| "—".into());
            let _ = matrix.write_string(line, 1 + ci as u16, cell);
            let _ = matrix.set_cell_format(line, 1 + ci as u16, &f_wrap());
        }
    }
    // Metric footer: one row per comparison metric so models line up
    // side by side (pass rate, tokens, latency, tool usage).
    let mut total_line = (names.len() + 2) as u32;
    let metric_rows: Vec<(&str, Vec<String>)> = vec![
        ("模型", runs.iter().map(|(run, _)| model_name_of(&run_cfg(run))).collect()),
        (
            "版本变体（技能/MCP）",
            runs.iter()
                .map(|(run, _)| {
                    let v = cfg_get(&run_cfg(run), "variant_label");
                    if v == "-" { "当前版本".to_string() } else { v }
                })
                .collect(),
        ),
        (
            "通过率（按已执行）",
            runs.iter()
                .map(|(run, _)| {
                    if run.done > 0 {
                        format!("{:.1}%", run.passed as f64 / run.done as f64 * 100.0)
                    } else {
                        "—".into()
                    }
                })
                .collect(),
        ),
        (
            "通过 / 未通过 / 待人工",
            runs.iter()
                .map(|(run, _)| format!("{} / {} / {}", run.passed, run.failed, (run.done - run.passed - run.failed).max(0)))
                .collect(),
        ),
        (
            "总 tokens",
            runs.iter().map(|(_, rows)| { let t = usage_totals(rows); if t.5 == 0 { "—".to_string() } else { t.2.to_string() } }).collect(),
        ),
        (
            "平均 tokens / 用例",
            runs.iter()
                .map(|(_, rows)| {
                    let t = usage_totals(rows);
                    if t.5 == 0 || rows.is_empty() { "—".to_string() } else { format!("{}", t.2 / rows.len() as i64) }
                })
                .collect(),
        ),
        (
            "平均耗时 / 用例 (s)",
            runs.iter()
                .map(|(_, rows)| {
                    if rows.is_empty() { "—".to_string() } else { format!("{:.1}", t_dur(rows) / rows.len() as f64 / 1000.0) }
                })
                .collect(),
        ),
        (
            "工具调用总数",
            runs.iter().map(|(_, rows)| usage_totals(rows).4.to_string()).collect(),
        ),
    ];
    for (label, values) in metric_rows {
        let _ = matrix.write_string(total_line, 0, label);
        let _ = matrix.set_cell_format(total_line, 0, &f_label());
        for (ci, value) in values.into_iter().enumerate() {
            let _ = matrix.write_string(total_line, 1 + ci as u16, value);
            let _ = matrix.set_cell_format(total_line, 1 + ci as u16, &f_label());
        }
        total_line += 1;
    }

    // "配置差异": what changes between the first run and every other run.
    let diff = wb.add_worksheet().set_name("配置差异")?;
    diff.set_column_width(0, 30)?;
    diff.set_column_width(1, 34)?;
    diff.set_column_width(2, 34)?;
    diff.set_column_width(3, 20)?;
    for (c, text) in ["对比基准", "配置项", "基准值", "对比值"].iter().enumerate() {
        let _ = diff.write_string(0, c as u16, *text);
        let _ = diff.set_cell_format(0, c as u16, &f_header());
    }
    let mut dline: u32 = 1;
    if let Some((base, _)) = runs.first() {
        for (run, _) in runs.iter().skip(1) {
            let changes = config_diff(base, run);
            if changes.is_empty() {
                let _ = diff.write_string(dline, 0, column_title(run));
                let _ = diff.write_string(dline, 1, "（配置完全相同）");
                let _ = diff.set_cell_format(dline, 1, &f_wrap());
                dline += 1;
                continue;
            }
            for (label, from, to) in changes {
                let _ = diff.write_string(dline, 0, column_title(run));
                let _ = diff.write_string(dline, 1, label);
                let _ = diff.write_string(dline, 2, from);
                let _ = diff.write_string(dline, 3, to);
                for c in 0u16..4 {
                    let _ = diff.set_cell_format(dline, c, &f_wrap());
                }
                dline += 1;
            }
        }
    }

    // "能力版本": one row per skill / MCP server, one column per run.
    let vers = wb.add_worksheet().set_name("能力版本")?;
    vers.set_column_width(0, 10)?;
    vers.set_column_width(1, 24)?;
    vers.set_column_width(2, 16)?;
    for i in 0..runs.len() {
        vers.set_column_width(3 + i as u16, 18)?;
    }
    for (c, text) in ["类型", "名称", "来源"].iter().enumerate() {
        let _ = vers.write_string(0, c as u16, *text);
        let _ = vers.set_cell_format(0, c as u16, &f_header());
    }
    for (i, (run, _)) in runs.iter().enumerate() {
        let _ = vers.write_string(0, 3 + i as u16, column_title(run));
        let _ = vers.set_cell_format(0, 3 + i as u16, &f_header());
    }
    let mut vline: u32 = 1;
    for (kind, detail_key) in [("技能", "skills_detail"), ("MCP", "mcp_detail")] {
        let mut names: Vec<String> = Vec::new();
        for (run, _) in runs {
            let caps: Value = serde_json::from_str(&run.capabilities_json).unwrap_or(Value::Null);
            for it in caps.get(detail_key).and_then(|v| v.as_array()).cloned().unwrap_or_default() {
                if let Some(n) = it.get("name").and_then(|v| v.as_str()) {
                    if !names.iter().any(|x| x == n) {
                        names.push(n.to_string());
                    }
                }
            }
        }
        for name in names {
            let _ = vers.write_string(vline, 0, kind);
            let _ = vers.write_string(vline, 1, &name);
            let mut origin = String::new();
            for (i, (run, _)) in runs.iter().enumerate() {
                let caps: Value = serde_json::from_str(&run.capabilities_json).unwrap_or(Value::Null);
                let item = caps
                    .get(detail_key)
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.iter().find(|x| x.get("name").and_then(|v| v.as_str()) == Some(name.as_str())))
                    .cloned();
                let cell = match &item {
                    Some(it) => match it.get("version").and_then(|v| v.as_i64()).unwrap_or(0) {
                        0 => "已加载（无版本）".to_string(),
                        n => format!("v{n}"),
                    },
                    None => "未加载".to_string(),
                };
                if origin.is_empty() {
                    origin = item.as_ref().and_then(|it| it.get("origin")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                }
                let _ = vers.write_string(vline, 3 + i as u16, cell);
            }
            let _ = vers.write_string(vline, 2, &origin);
            vline += 1;
        }
    }

    let overview = wb.add_worksheet().set_name("各运行概览")?;
    overview.set_column_width(0, 22)?;
    overview.set_column_width(1, 60)?;
    let mut line: u32 = 0;
    for (run, _) in runs {
        let cfg: Value = serde_json::from_str(&run.config_json).unwrap_or(Value::Null);
        let caps: Value = serde_json::from_str(&run.capabilities_json).unwrap_or(Value::Null);
        for (label, value) in summary_values(run, &cfg, &caps) {
            put_label_value(overview, line, &label, &value);
            line += 1;
        }
        line += 1;
    }

    Ok(wb.save_to_buffer()?)
}

/// Dataset sheet layout, shared by the template and the export so a round
/// trip (export → edit → re-upload) keeps working. Header names match what
/// `bench::dataset::parse_xlsx` recognises.
const DATASET_HEADERS: [&str; 5] = ["名称", "提示词", "期望", "判分", "备注"];

fn dataset_sheet(ws: &mut Worksheet) -> Result<()> {
    let header = f_header();
    for (col, width) in [(0u16, 20.), (1, 60.), (2, 40.), (3, 12.), (4, 30.)] {
        ws.set_column_width(col, width)?;
    }
    for (c, text) in DATASET_HEADERS.iter().enumerate() {
        let _ = ws.write_string(0, c as u16, *text);
        let _ = ws.set_cell_format(0, c as u16, &header);
    }
    Ok(())
}

fn judge_vocabulary() -> [&'static str; 7] {
    [
        "判分列取值：",
        "contains —— 回答包含「期望」文本即通过（默认，有期望时）",
        "exact —— 回答与「期望」完全一致才通过",
        "regex —— 「期望」为正则表达式，回答能匹配即通过",
        "manual —— 人工判分，不自动给结论（无期望时默认）",
        "留空时：有期望 → contains；无期望 → manual",
        "只读取第一个工作表；「提示词」为空的行会被跳过。",
    ]
}

fn add_help_sheet(wb: &mut Workbook) -> Result<()> {
    let help = wb.add_worksheet().set_name("说明")?;
    help.set_column_width(0, 80)?;
    for (row, line) in judge_vocabulary().iter().enumerate() {
        let _ = help.write_string(row as u32, 0, *line);
    }
    Ok(())
}

fn add_dataset_sheet(wb: &mut Workbook) -> Result<()> {
    let ws = wb.add_worksheet().set_name("评测集")?;
    dataset_sheet(ws)?;
    Ok(())
}

/// A blank upload template: header row + judge vocabulary sheet.
pub fn dataset_template() -> Result<Vec<u8>> {
    let mut wb = Workbook::new();
    add_dataset_sheet(&mut wb)?;
    // One example row shows the expected shape; delete it before uploading.
    let ws = wb.worksheet_from_name("评测集")?;
    let wrap = f_wrap();
    for (col, text) in [
        "示例（上传前可删除）",
        "请用一句话说明你负责的这个函数做什么",
        "函数",
        "contains",
        "规则匹配示例",
    ]
    .iter()
    .enumerate()
    {
        let _ = ws.write_string(1, col as u16, *text);
        let _ = ws.set_cell_format(1, col as u16, &wrap);
    }
    add_help_sheet(&mut wb)?;
    Ok(wb.save_to_buffer()?)
}

/// Export a stored dataset back to the upload format (columns identical to
/// the template, so the file can be edited and re-uploaded as-is).
pub fn dataset_report(cases: &[crate::store::BenchCase]) -> Result<Vec<u8>> {
    let mut wb = Workbook::new();
    let ws = wb.add_worksheet().set_name("评测集")?;
    dataset_sheet(ws)?;
    let wrap = f_wrap();
    for (i, c) in cases.iter().enumerate() {
        let row = (i + 1) as u32;
        let _ = ws.write_string(row, 0, &c.name);
        let _ = ws.write_string(row, 1, &c.prompt);
        let _ = ws.write_string(row, 2, &c.expected);
        let _ = ws.write_string(row, 3, &c.judge);
        let _ = ws.write_string(row, 4, &c.note);
        for col in [0u16, 1, 2, 4] {
            let _ = ws.set_cell_format(row, col, &wrap);
        }
    }
    let _ = ws.set_freeze_panes(1, 0);
    add_help_sheet(&mut wb)?;
    Ok(wb.save_to_buffer()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{BenchCase, BenchUsage};

    fn sample_usage() -> BenchUsage {
        BenchUsage { input_tokens: 100, output_tokens: 20, total_tokens: 120, tool_calls: 2, turns: 1, reported: true, ..Default::default() }
    }

    fn sample_run_with_model(name: &str) -> BenchRun {
        let mut run = sample_run();
        run.config_json = format!(r#"{{"provider":"openai","model":"qwen","model_name":"{name}","role":"编码助手"}}"#);
        run
    }

    fn sample_run() -> BenchRun {
        BenchRun {
            id: "br-1".into(),
            name: "冒烟测试".into(),
            dataset_id: "bd-1".into(),
            dataset_name: "示例数据集".into(),
            status: "done".into(),
            config_json: r#"{"provider":"openai","model":"qwen","role":"编码助手"}"#.into(),
            capabilities_json: r#"{"skills":["git"],"mcp_servers":[]}"#.into(),
            variant_json: "{}".into(),
            created_at: 0,
            finished_at: Some(1),
            total: 2,
            done: 2,
            passed: 1,
            failed: 1,
            error: String::new(),
        }
    }

    fn sample_rows() -> Vec<ReportRow> {
        let mk = |seq: i64, name: &str, passed: Option<i64>| ReportRow {
            result: crate::store::BenchResultRow {
                id: format!("bres-{seq}"),
                run_id: "br-1".into(),
                case_id: format!("bc-{seq}"),
                seq,
                session_id: format!("s-{seq}"),
                answer: "答案文本".into(),
                judge: "contains".into(),
                passed,
                detail: String::new(),
                manual_note: String::new(),
                duration_ms: 1000,
                usage: sample_usage(),
            },
            case_name: name.to_string(),
            expected: "期望".into(),
        };
        vec![mk(0, "用例A", Some(1)), mk(1, "用例B", Some(0))]
    }

    #[test]
    fn usage_totals_sum_rows() {
        let rows = sample_rows();
        let t = usage_totals(&rows);
        assert_eq!(t.5, 2); // both rows report usage
        assert_eq!(t.4, 4); // 2 tool calls per row
    }

    #[test]
    fn run_report_produces_xlsx_bytes() {
        let bytes = run_report(&sample_run(), &sample_rows()).unwrap();
        assert!(bytes.len() > 1000);
        // xlsx = zip archive, magic "PK".
        assert_eq!(&bytes[0..2], b"PK");
    }

    fn run_with_caps(model: &str, variant: &str, caps: &str) -> BenchRun {
        let mut run = sample_run();
        run.name = format!("{model}-{variant}");
        run.config_json = format!(
            r#"{{"provider":"openai","model":"{model}","model_name":"{model}","role":"编码助手","variant_label":"{variant}"}}"#
        );
        run.capabilities_json = caps.to_string();
        run
    }

    #[test]
    fn config_diff_reports_skill_and_mcp_version_changes() {
        let base = run_with_caps(
            "m1",
            "当前版本",
            r#"{"skills_detail":[{"name":"git","version":2,"origin":"workspace-db"}],
                "mcp_detail":[{"name":"fs","version":1,"origin":"workspace-db"}]}"#,
        );
        let other = run_with_caps(
            "m1",
            "skill git v2 → v3",
            r#"{"skills_detail":[{"name":"git","version":3,"origin":"workspace-db"}],
                "mcp_detail":[]}"#,
        );
        let changes = config_diff(&base, &other);
        assert!(changes.iter().any(|(l, a, b)| l == "技能 git" && a == "v2" && b == "v3"));
        assert!(changes.iter().any(|(l, a, b)| l == "MCP fs" && a == "v1" && b == "未加载"));
        assert!(!changes.iter().any(|(l, _, _)| l == "模型"));
        assert!(column_title(&other).contains("[skill git v2 → v3]"));
    }

    #[test]
    fn compare_report_lists_models_and_tokens() {
        let runs = vec![
            (sample_run_with_model("模型甲"), sample_rows()),
            (sample_run_with_model("模型乙"), sample_rows()),
        ];
        let bytes = compare_report(&runs).unwrap();
        assert_eq!(&bytes[0..2], b"PK");
        assert_eq!(model_name_of(&run_cfg(&runs[1].0)), "模型乙");
        let t = usage_totals(&runs[0].1);
        assert_eq!(t.2, 240); // 2 cases × 120 tokens
    }

    #[test]
    fn compare_report_produces_xlsx_bytes() {
        let runs = vec![
            (sample_run(), sample_rows()),
            (
                BenchRun { id: "br-2".into(), name: "第二次".into(), ..sample_run() },
                sample_rows(),
            ),
        ];
        let bytes = compare_report(&runs).unwrap();
        assert_eq!(&bytes[0..2], b"PK");
    }

    #[test]
    fn dataset_roundtrip_via_calamine() {
        // Build an xlsx the way a user would author a dataset, then parse it.
        use rust_xlsxwriter::Workbook;
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        ws.write_string(0, 0, "名称").unwrap();
        ws.write_string(0, 1, "提示词").unwrap();
        ws.write_string(0, 2, "期望").unwrap();
        ws.write_string(0, 3, "判分").unwrap();
        ws.write_string(1, 0, "求和").unwrap();
        ws.write_string(1, 1, "1+1 等于几？").unwrap();
        ws.write_string(1, 2, "2").unwrap();
        ws.write_string(1, 3, "exact").unwrap();
        ws.write_string(2, 1, "说你好").unwrap();
        let bytes = wb.save_to_buffer().unwrap();
        let cases = super::super::dataset::parse_xlsx(&bytes).unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].name, "求和");
        assert_eq!(cases[0].prompt, "1+1 等于几？");
        assert_eq!(cases[0].judge, "exact");
        assert_eq!(cases[1].judge, "manual"); // no expected → manual
    }

    #[test]
    fn bench_case_row_shape_matches_store() {
        // Ensures the ReportRow join uses real store types.
        let c = BenchCase {
            id: "bc-1".into(),
            dataset_id: "bd-1".into(),
            seq: 0,
            name: "n".into(),
            prompt: "p".into(),
            expected: "e".into(),
            judge: "contains".into(),
            note: String::new(),
        };
        assert_eq!(c.judge, "contains");
    }
}

#[cfg(test)]
mod dataset_export_tests {
    use super::*;
    use crate::store::BenchCase;

    fn mk(id: &str, seq: i64, name: &str, judge: &str) -> BenchCase {
        BenchCase {
            id: id.into(),
            dataset_id: "bd-1".into(),
            seq,
            name: name.into(),
            prompt: format!("问题 {seq}"),
            expected: "期望值".into(),
            judge: judge.into(),
            note: "备注".into(),
        }
    }

    #[test]
    fn template_parses_as_one_example_case() {
        let bytes = dataset_template().unwrap();
        assert_eq!(&bytes[0..2], b"PK");
        // The template ships one example row so users can see the shape.
        let cases = crate::bench::dataset::parse_xlsx(&bytes).unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].judge, "contains");
    }

    #[test]
    fn export_round_trips_through_importer() {
        let cases = vec![mk("a", 0, "用例A", "exact"), mk("b", 1, "用例B", "regex")];
        let bytes = dataset_report(&cases).unwrap();
        assert_eq!(&bytes[0..2], b"PK");
        let parsed = crate::bench::dataset::parse_xlsx(&bytes).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "用例A");
        assert_eq!(parsed[0].judge, "exact");
        assert_eq!(parsed[1].prompt, "问题 1");
        assert_eq!(parsed[1].judge, "regex");
        assert_eq!(parsed[1].note, "备注");
    }
}
