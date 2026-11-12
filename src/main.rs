//! rcode — a Web coding agent built on the rpi (pi-rust) library stack.
//!
//!   rpi-ai     model adapters + message/stream types
//!   rpi-agent  the agent loop, events, tools, cancellation
//!   rpi-tools  read/write/edit/bash/grep/find/ls + execution environment
//!
//! The Web layer adds: multi-session management, an append-only replayable
//! event log (SSE), human approval gates, file tree and diff views.
//! No plugin system is involved.

mod api;
mod events;
mod faux;
mod protocol;
mod session;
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
use crate::store::Store;

#[tokio::main]
async fn main() -> Result<()> {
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

    let store = Store::new(&workspace)?;
    let env_key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
    let mut config = store.load_config(&workspace, &env_key);
    if let Ok(base) = std::env::var("OPENAI_BASE_URL") {
        if config.provider != "faux" || config.base_url.is_empty() {
            config.base_url = base;
        }
    }
    if let Ok(model) = std::env::var("OPENAI_MODEL") {
        if !env_key.is_empty() {
            config.model_id = model;
        }
    }

    let auto_approve = Arc::new(AtomicBool::new(config.auto_approve));
    let shared_config: SharedConfig = Arc::new(RwLock::new(config));

    let mut sessions = HashMap::new();
    for meta in store.list_sessions() {
        sessions.insert(
            meta.id.clone(),
            Session::new(
                store.clone(),
                meta,
                shared_config.clone(),
                auto_approve.clone(),
            ),
        );
    }

    let addr = std::env::var("RCODE_ADDR").unwrap_or_else(|_| "127.0.0.1:7878".into());
    let state = Arc::new(AppState {
        store,
        config: shared_config,
        auto_approve,
        sessions: RwLock::new(sessions),
        addr: addr.clone(),
    });

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("rcode web  ->  http://{addr}");
    println!("workspace  ->  {}", workspace.display());
    println!("mode       ->  faux (offline demo) by default; Settings -> openai for a real model");
    axum::serve(listener, api::router(state)).await?;
    Ok(())
}
