//! Judge a case's answer. Four modes: contains / regex / exact / manual.
//! Manual cases stay pending until a human records the verdict.

use serde_json::{json, Value};

/// Verdict of an automatic judge. `manual` cases return `None`.
pub struct Verdict {
    pub passed: Option<bool>,
    pub detail: String,
}

pub fn judge(judge_mode: &str, expected: &str, answer: &str) -> Verdict {
    match judge_mode {
        "contains" => {
            let exp = expected.trim();
            if exp.is_empty() {
                return Verdict { passed: None, detail: "未配置期望内容，转为人工判分".into() };
            }
            let hit = answer.contains(exp);
            Verdict {
                passed: Some(hit),
                detail: if hit {
                    format!("包含期望片段「{}」", abbreviate(exp))
                } else {
                    format!("未找到期望片段「{}」", abbreviate(exp))
                },
            }
        }
        "exact" => {
            let hit = answer.trim() == expected.trim();
            Verdict {
                passed: Some(hit),
                detail: if hit { "与期望完全一致".into() } else { "与期望不完全一致".into() },
            }
        }
        "regex" => match regex_lite_match(expected.trim(), answer) {
            Ok(hit) => Verdict {
                passed: Some(hit),
                detail: if hit { "正则匹配成功".into() } else { "正则不匹配".into() },
            },
            Err(e) => Verdict { passed: None, detail: format!("正则无效，转为人工判分：{e}") },
        },
        _ => Verdict { passed: None, detail: "人工判分".into() },
    }
}

/// Convenience wrapper for the JSON API view.
pub fn verdict_json(judge_mode: &str, expected: &str, answer: &str) -> Value {
    let v = judge(judge_mode, expected, answer);
    json!({ "passed": v.passed, "detail": v.detail })
}

fn abbreviate(s: &str) -> String {
    let mut s: String = s.chars().take(60).collect();
    if s.chars().count() == 60 {
        s.push('…');
    }
    s
}

/// Regex matching with a bounded complexity guard: a small, safe subset via
/// the already-vendored `regex` crate (pinned by lookup_tools).
fn regex_lite_match(pattern: &str, text: &str) -> Result<bool, String> {
    let re = regex::Regex::new(pattern).map_err(|e| e.to_string())?;
    Ok(re.is_match(text))
}
