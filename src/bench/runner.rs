//! Execute a benchmark run: for every case in the dataset, create a fresh
//! session (so each case starts from a clean context), run the prompt with the
//! selected model and the current role, auto-approve tool calls, judge the
//! final answer and persist the result. The model/role/MCP/skill snapshot and
//! per-case token usage recorded here are what the report exports later.
//!
//! A "batch" can cover several models: each model gets its own run row, so
//! every run is directly comparable in the comparison report.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use rpi_agent::AgentMessage;
use rpi_ai::Content;
use serde_json::{json, Value};

use crate::api::{AppState, SharedState};
use crate::auth::Principal;
use crate::protocol::{now_ms, AppConfig, SessionMeta};
use crate::session::Session;
use crate::store::{BenchResultRow, BenchRunNew, WorkspaceDb};

/// Hard ceiling per case so a stuck model call cannot wedge a whole run.
const CASE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// One model to evaluate. `registry_id` is empty for "whatever is active now".
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ModelPick {
    #[serde(default)]
    pub registry_id: String,
}

/// Kick off one run per selected model in the background. Returns the ids of
/// the created runs (same order as the picks).
pub async fn start_batch(
    state: SharedState,
    user: Principal,
    dataset_id: &str,
    models: Vec<ModelPick>,
    name: Option<String>,
) -> Result<Vec<String>> {
    let root = state.workspace_for(&user).await?;
    let ws = state.global.ensure_workspace(&root, "workspace")?;
    let db = state
        .workspace_db(&ws.id)
        .await
        .ok_or_else(|| anyhow!("工作区数据库未就绪：{}", ws.path))?;
    let cases = db.bench_dataset_cases(dataset_id)?;
    if cases.is_empty() {
        bail!("数据集为空，无法运行");
    }
    let dataset_name = db
        .bench_dataset_list()?
        .into_iter()
        .find(|d| d.id == dataset_id)
        .map(|d| d.name)
        .unwrap_or_else(|| dataset_id.to_string());

    // Default: the caller's active model.
    let picks = if models.is_empty() { vec![ModelPick { registry_id: String::new() }] } else { models };
    let registry = state.global.models()?;
    let snapshot = capability_snapshot(&state, &user).await;
    let role = role_name(&state).unwrap_or_else(|| "未知".into());

    let mut run_ids = Vec::new();
    for pick in picks {
        let cfg = if pick.registry_id.is_empty() {
            state.effective_config_for(&user).await?
        } else {
            state.global.effective_config_with_model(&pick.registry_id)?
        };
        let (model_label, registry_id) = registry
            .iter()
            .find(|m| m.id == pick.registry_id || (pick.registry_id.is_empty() && m.model_id == cfg.model_id && m.provider == cfg.provider))
            .map(|m| (m.name.clone(), m.id.clone()))
            .unwrap_or_else(|| (cfg.model_id.clone(), pick.registry_id.clone()));
        let config_view = json!({
            "provider": cfg.provider,
            "model": cfg.model_id,
            "model_name": model_label,
            "model_registry_id": registry_id,
            "role": role,
            "base_url": cfg.base_url,
            "auto_approve": true,
            "max_tokens": cfg.max_tokens,
        });
        let run_name = match &name {
            Some(n) if !n.trim().is_empty() => n.clone(),
            _ => format!("{} · {} · {}", dataset_name, model_label, local_time()),
        };
        let run_id = db.bench_run_create(&BenchRunNew {
            name: run_name,
            dataset_id: dataset_id.to_string(),
            dataset_name: dataset_name.clone(),
            config_json: config_view.to_string(),
            capabilities_json: snapshot.to_string(),
            total: cases.len() as i64,
        })?;
        run_ids.push(run_id);
    }

    let state = state.clone();
    let user = user.clone();
    let ids = run_ids.clone();
    tokio::spawn(async move {
        // Runs execute one after another: parallel model calls would compete
        // for the same provider rate limits and skew the timings.
        for id in ids {
            if let Err(e) = execute(&state, user.clone(), id.clone()).await {
                tracing::error!("bench run {id} failed: {e:#}");
            }
        }
    });
    Ok(run_ids)
}

/// Run every case sequentially, updating the run row as it goes.
async fn execute(state: &SharedState, user: Principal, run_id: String) -> Result<()> {
    let root = state.workspace_for(&user).await?;
    let ws = state.global.ensure_workspace(&root, "workspace")?;
    let db = state
        .workspace_db(&ws.id)
        .await
        .ok_or_else(|| anyhow!("工作区数据库未就绪：{}", ws.path))?;
    let run = db
        .bench_run_get(&run_id)?
        .ok_or_else(|| anyhow!("运行不存在：{run_id}"))?;
    let cases = db.bench_dataset_cases(&run.dataset_id)?;
    let ws_id = ws.id.clone();
    let ws_path = ws.path.clone();

    // The run row already pinned the model at creation time; re-resolve it so
    // a later registry edit does not silently change what gets evaluated.
    let cfg_view: Value = serde_json::from_str(&run.config_json).unwrap_or(Value::Null);
    let registry_id = cfg_view
        .get("model_registry_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let mut cfg = if registry_id.is_empty() {
        state.effective_config_for(&user).await?
    } else {
        state.global.effective_config_with_model(registry_id)?
    };
    // Benchmark sessions must not sit waiting for human approval: tool calls
    // are auto-approved so a case can finish unattended.
    cfg.auto_approve = true;

    let mut fatal: Option<String> = None;
    for case in &cases {
        let started = Instant::now();
        let outcome =
            run_case(state, &user, db.clone(), &cfg, &run_id, case, &ws_id, &ws_path).await;
        let (session_id, answer, passed, detail, usage) = match outcome {
            Ok(v) => v,
            Err(e) => (
                String::new(),
                String::new(),
                Some(0),
                format!("执行失败：{e:#}"),
                Usage::default(),
            ),
        };
        let row = BenchResultRow {
            id: String::new(), // assigned by the store on insert
            run_id: run_id.clone(),
            case_id: case.id.clone(),
            seq: case.seq,
            session_id,
            answer,
            judge: case.judge.clone(),
            passed,
            detail,
            manual_note: String::new(),
            duration_ms: started.elapsed().as_millis() as i64,
            usage,
        };
        if let Err(e) = db.bench_result_upsert(&row) {
            fatal = Some(format!("写入结果失败：{e:#}"));
            break;
        }
        let _ = db.bench_run_refresh_counters(&run_id);
    }

    let status = if fatal.is_some() { "error" } else { "done" };
    let _ = db.bench_run_update_status(&run_id, status, fatal.as_deref().unwrap_or(""));
    Ok(())
}

type CaseOutcome = (String, String, Option<i64>, String, Usage);

/// Create a fresh session, run one prompt, collect usage and judge the answer.
async fn run_case(
    state: &SharedState,
    user: &Principal,
    db: std::sync::Arc<WorkspaceDb>,
    cfg: &AppConfig,
    run_id: &str,
    case: &crate::store::BenchCase,
    ws_id: &str,
    ws_path: &str,
) -> Result<CaseOutcome> {
    let meta = SessionMeta {
        id: format!("s-{}", uuid::Uuid::new_v4().simple()),
        title: format!("[bench] {} · {}", run_name(&db, run_id), case.name),
        created_at: now_ms(),
        provider: cfg.provider.clone(),
        model: if cfg.provider == "faux" { "faux-script".into() } else { cfg.model_id.clone() },
        workspace_id: ws_id.to_string(),
        workspace: ws_path.to_string(),
    };
    db.save_meta(&meta)?;
    if state.auth.read().await.enabled {
        state.global.claim_session(&meta.id, &user.username)?;
    }
    let session = Session::new(
        db.clone(),
        state.global.clone(),
        meta.clone(),
        state.config.clone(),
        state.auto_approve.clone(),
    );
    session.resolve_managed_capabilities(state, user).await;
    state.sessions.write().await.insert(meta.id.clone(), session.clone());

    let runner = session.clone();
    let text = case.prompt.clone();
    let images = Vec::new();
    let cfg_case = cfg.clone();
    let run = tokio::time::timeout(CASE_TIMEOUT, runner.run_prompt(text, images, cfg_case));
    match run.await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(anyhow!("模型执行失败：{e:#}")),
        Err(_) => {
            let _ = session.cancel().await;
            return Err(anyhow!("单用例超时（超过 15 分钟），已中断"));
        }
    }

    let messages = db.read_messages(&meta.id)?;
    let answer = final_answer(&messages);
    let usage = collect_usage(&messages);
    let v = crate::bench::judge::judge(&case.judge, &case.expected, &answer);
    let passed = v.passed.map(i64::from);
    Ok((meta.id, answer, passed, v.detail, usage))
}

pub use crate::store::{BenchUsage as Usage, collect_usage};

/// The last assistant text message is "the answer" for judging purposes.
fn final_answer(messages: &[AgentMessage]) -> String {
    messages
        .iter()
        .rev()
        .find_map(|m| match m {
            AgentMessage::Assistant(a) => Some(Content::text_only(&a.content, "\n")),
            _ => None,
        })
        .unwrap_or_default()
}

fn run_name(db: &WorkspaceDb, run_id: &str) -> String {
    db.bench_run_get(run_id).ok().flatten().map(|r| r.name).unwrap_or_else(|| run_id.to_string())
}

/// Names-only snapshot of the skills / MCP servers a session in this workspace
/// would load right now (workspace DB rows + granted global rows), mirroring
/// `Session::resolve_managed_capabilities` without provisioning anything.
async fn capability_snapshot(state: &AppState, user: &Principal) -> Value {
    let (_, db) = match state.workspace_db_for(user).await {
        Ok(v) => v,
        Err(_) => return json!({ "skills": [], "mcp_servers": [], "note": "工作区数据库不可用" }),
    };
    let enforced = state.auth.read().await.enabled;
    let is_admin = !enforced || user.is_admin();
    let allowed_mcp = state.global.grants_for_user(&user.username, "mcp").unwrap_or_default();
    let allowed_skill = state.global.grants_for_user(&user.username, "skill").unwrap_or_default();

    let mut skills: Vec<String> = db
        .ws_skill_list()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.enabled)
        .map(|s| s.name)
        .collect();
    let mut mcp: Vec<String> = db
        .ws_mcp_list()
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.enabled)
        .map(|m| m.name)
        .collect();
    for m in state.global.mcp_list().unwrap_or_default() {
        if m.enabled && (is_admin || allowed_mcp.iter().any(|id| id == &m.id)) && !mcp.contains(&m.name) {
            mcp.push(m.name);
        }
    }
    for s in state.global.skills_list().unwrap_or_default() {
        if s.enabled && (is_admin || allowed_skill.iter().any(|id| id == &s.id)) && !skills.contains(&s.name) {
            skills.push(s.name);
        }
    }
    json!({ "skills": skills, "mcp_servers": mcp })
}

fn role_name(state: &AppState) -> Option<String> {
    let active = state.global.active_role_id().ok()?;
    state
        .global
        .roles()
        .ok()?
        .into_iter()
        .find(|r| r.id == active)
        .map(|r| r.name)
}

/// Compact local timestamp used in default run names.
fn local_time() -> String {
    let secs = now_ms() / 1000;
    // Days since 1970-01-01 → civil date (Howard Hinnant's algorithm), plus a
    // plain UTC hh:mm — the run row itself carries the precise created_at.
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let h = rem / 3600;
    let mi = (rem % 3600) / 60;
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}")
}

#[cfg(test)]
mod usage_tests {
    #[test]
    fn usage_default_reports_nothing() {
        let u = crate::store::BenchUsage::default();
        assert!(!u.reported);
        assert_eq!(u.total_tokens, 0);
        assert_eq!(u.tool_calls, 0);
    }
}
