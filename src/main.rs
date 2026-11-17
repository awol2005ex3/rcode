//! rcode — a Web coding agent built on the rpi (pi-rust) library stack.
//!
//! Configuration lives in `~/.rcode/config.sqlite` (models / workspaces /
//! misc config); each workspace owns `<workspace>/.rcode/workspace.sqlite`
//! (session / events / messages). The only plugin system is a frontend-only
//! one: JS/CSS bundles under `<user dir>/.rcode/plugins/<name>/plugin.yaml`
//! that re-render tool-call output in the browser; no native code is loaded.

mod api;
mod auth;
mod capabilities;
mod context_stats;
mod events;
mod export;
mod faux;
mod git;
mod mcp;
mod plugins;
mod protocol;
mod sandbox;
mod session;
mod skills;
mod store;
mod tools;
mod workspace;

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
    async_main()
}

#[tokio::main]
async fn async_main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "rcode=info,axum=warn".into()),
        )
        .init();

    let raw_workspace = std::env::var("RCODE_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or(std::env::current_dir()?);
    // Windows canonicalize() returns a \\?\ verbatim path; keep the plain
    // absolute form for display and for paths shown in the Web UI.
    let workspace = match raw_workspace.canonicalize() {
        Ok(path) if path.to_string_lossy().starts_with(r"\\?\") => raw_workspace,
        Ok(path) => path,
        Err(_) => raw_workspace,
    };

    let global = Arc::new(GlobalDb::open(&workspace)?);
    let effective = global.effective_config()?;
    let auto_approve = Arc::new(AtomicBool::new(effective.auto_approve));
    let shared_config: SharedConfig = Arc::new(RwLock::new(effective));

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
                    meta,
                    shared_config.clone(),
                    auto_approve.clone(),
                ),
            );
        }
    }

    let auth_cfg = global.auth_config()?;
    let addr = std::env::var("RCODE_ADDR").unwrap_or_else(|_| "127.0.0.1:7878".into());
    // Frontend plugins are discovered once at startup. Adding / editing a
    // plugin requires a restart (the browser fetches assets from this snapshot).
    let plugins = Arc::new(plugins::discover());
    let state = Arc::new(AppState {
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
    });

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("rcode web  ->  http://{addr}");
    println!("config db  ->  {}", global.path.display());
    println!(
        "workspaces ->  {} registered, {} models",
        global.workspaces()?.len(),
        global.models()?.len()
    );
    println!("plugins    ->  {} discovered", state.plugins.plugins.len());
    for err in &state.plugins.errors {
        tracing::warn!("plugin: {err}");
    }
    axum::serve(listener, api::router(state)).await?;
    Ok(())
}
