//! rcode — a Web coding agent built on the rpi (pi-rust) library stack.
//!
//! Configuration lives in `~/.rcode/config.sqlite` (models / workspaces /
//! misc config); each workspace owns `<workspace>/.rcode/workspace.sqlite`
//! (session / events / messages). The only plugin system is a frontend-only
//! one: JS/CSS bundles under `<user dir>/.rcode/plugins/<name>/plugin.yaml`
//! that re-render tool-call output in the browser; no native code is loaded.
//!
//! Module tree (each group lives in its own directory; see that directory's
//! `mod.rs` for what it contains):
//!
//!   server/         HTTP + SSE surface, auth, frontend plugin discovery
//!   agent/          session loop, tools, capabilities, MCP, skills
//!   storage/        config/session DBs, event bus, wire protocol
//!   workspace/      workspace file ops and git integration
//!   export/         transcript export helpers
//!   context_stats/  context-window statistics
//!   sandbox/        Landlock confinement helper + shell resolution

// Each functional group lives in its own directory. Where a directory's name
// collides with one of its leaf modules (workspace/, sandbox/, export/,
// context_stats/) we pull the directory in under a private alias via #[path]
// and then re-export the leaves at the crate root — otherwise `mod workspace`
// and `pub use workspace::workspace` would fight over the same root name.

mod agent;
mod bench;
mod server;
mod storage;

#[cfg(any(feature = "desktop", feature = "mobile"))]
mod desktop;

#[path = "workspace/mod.rs"]
mod workspace_dir;
#[path = "sandbox/mod.rs"]
mod sandbox_dir;
#[path = "export/mod.rs"]
mod export_dir;
#[path = "context_stats/mod.rs"]
mod context_stats_dir;

// Re-export every leaf module at the crate root so the long-standing
// `crate::<module>::` paths keep working unchanged after the directory
// split. This is a pure aliasing layer — no behaviour lives here.
pub use agent::{
    capabilities, compaction, edit_diff_util, edit_tool, faux, interaction, mcp, nudge,
    search_tools, session, skills, tools, unload,
};
pub use bench::{dataset, export as bench_export, judge, runner};
pub use export_dir::export;
pub use sandbox_dir::sandbox;
pub use server::{api, auth, plugins};
pub use storage::{events, protocol, store};
pub use workspace_dir::{git, workspace};
pub use context_stats_dir::context_stats;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use tokio::sync::RwLock;

use crate::api::AppState;
use crate::session::{Session, SharedConfig};
use crate::store::{GlobalDb, WorkspaceDb};

fn main() -> Result<()> {
    // Landlock helper: a hidden subcommand that confines itself and execs the
    // real shell. Must run before the Tokio runtime so the process is
    // single-threaded when restrict_self() is called. On Linux this either
    // never returns (exec) or exits; on other platforms it returns false.
    if sandbox::maybe_run_helper() {
        return Ok(());
    }
    #[cfg(any(feature = "desktop", feature = "mobile"))]
    {
        return desktop::run();
    }
    #[cfg(not(any(feature = "desktop", feature = "mobile")))]
    {
        async_main()
    }
}

#[tokio::main]
async fn async_main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "rcode=info,axum=warn".into()),
        )
        .init();

    tracing::info!("{}", sandbox::status_line());

    let state = build_app_state()?;
    let (cli_host, cli_port) = parse_bind_args();
    let addr = resolve_addr(cli_host, cli_port);
    // Background catch-up for the session full-text index (see api.rs).
    // DIAG: temporarily disabled
    // api::warm_search_index(state.clone()).await;

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("rcode web  ->  http://{addr}");
    println!("config db  ->  {}", state.global.path.display());
    println!(
        "workspaces ->  {} registered, {} models",
        state.global.workspaces()?.len(),
        state.global.models()?.len()
    );
    println!("plugins    ->  {} discovered", state.plugins.plugins.len());
    for err in &state.plugins.errors {
        tracing::warn!("plugin: {err}");
    }
    axum::serve(listener, api::router(state)).await?;
    Ok(())
}

/// Build the shared AppState from config DB + workspace DBs + sessions.
/// Used by both the web entry (async_main) and the desktop entry (desktop::run).
pub fn build_app_state() -> Result<Arc<AppState>> {
    let raw_workspace = std::env::var("RCODE_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or(std::env::current_dir()?);
    let workspace = match raw_workspace.canonicalize() {
        Ok(path) if path.to_string_lossy().starts_with(r"\\?\") => raw_workspace,
        Ok(path) => path,
        Err(_) => raw_workspace,
    };

    let global = Arc::new(GlobalDb::open(&workspace)?);
    let effective = global.effective_config()?;
    let auto_approve = Arc::new(AtomicBool::new(effective.auto_approve));
    let shared_config: SharedConfig = Arc::new(RwLock::new(effective));
    // One throttle for the whole process: per-model limits must hold across
    // sessions, sub-agents and auxiliary calls (see `agent/ratelimit.rs`).
    let limiter = Arc::new(crate::agent::ratelimit::RateLimiter::new());

    let mut workspace_dbs = HashMap::new();
    for ws in global.workspaces()? {
        match WorkspaceDb::open(&ws) {
            Ok(db) => {
                workspace_dbs.insert(ws.id.clone(), Arc::new(db));
            }
            Err(err) => tracing::warn!("workspace {} unavailable: {err:#}", ws.path),
        }
    }

    let mut sessions = HashMap::new();
    for db in workspace_dbs.values() {
        for meta in db.list_sessions()? {
            sessions.insert(
                meta.id.clone(),
                Session::new(
                    db.clone(),
                    global.clone(),
                    meta,
                    shared_config.clone(),
                    auto_approve.clone(),
                    limiter.clone(),
                ),
            );
        }
    }

    let auth_cfg = global.auth_config()?;
    let (cli_host, cli_port) = parse_bind_args();
    let addr = resolve_addr(cli_host, cli_port);
    let plugins = Arc::new(plugins::discover());

    Ok(Arc::new(AppState {
        global: global.clone(),
        workspaces: RwLock::new(workspace_dbs),
        config: shared_config,
        auto_approve,
        sessions: RwLock::new(sessions),
        uploads: tokio::sync::Mutex::new(HashMap::new()),
        auth: RwLock::new(auth_cfg),
        auth_runtime: std::sync::Mutex::new(crate::auth::AuthRuntime::default()),
        addr: addr.clone(),
        plugins,
        limiter,
    }))
}

/// Minimal `--host` / `--port` CLI parser. clap 不是必须的依赖，手写一小段
/// 循环保持依赖面扁平，未知标志忽略（便于未来扩展）。
fn parse_bind_args() -> (Option<String>, Option<u16>) {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut host = None;
    let mut port = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" if i + 1 < args.len() => {
                host = Some(args[i + 1].clone());
                i += 2;
            }
            "--port" if i + 1 < args.len() => match args[i + 1].parse::<u16>() {
                Ok(p) if p > 0 => {
                    port = Some(p);
                    i += 2;
                }
                Ok(_) => {
                    eprintln!("rcode: --port 必须是 1-65535 的整数（0 无效）");
                    std::process::exit(2);
                }
                Err(_) => {
                    eprintln!(
                        "rcode: --port 需要一个 1-65535 的整数，收到 {:?}",
                        args[i + 1]
                    );
                    std::process::exit(2);
                }
            },
            _ => i += 1,
        }
    }
    (host, port)
}

/// 解析绑定地址。优先级：CLI > 环境变量 > 旧环境变量 `RCODE_ADDR` > 内建默认。
fn resolve_addr(cli_host: Option<String>, cli_port: Option<u16>) -> String {
    let env_host =
        std::env::var("RCODE_HOST").ok().filter(|s| !s.is_empty());
    let env_port = std::env::var("RCODE_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&p| p > 0);
    let env_addr =
        std::env::var("RCODE_ADDR").ok().filter(|s| !s.is_empty());

    if let Some(addr) = env_addr {
        // 旧版完整的 host:port 字符串，直接覆盖。
        return addr;
    }

    let host = cli_host
        .or(env_host)
        .unwrap_or_else(|| "0.0.0.0".to_string());
    let port = cli_port.or(env_port).unwrap_or(7878);
    format!("{host}:{port}")
}
