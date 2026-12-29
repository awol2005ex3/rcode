//! Desktop entry point: runs the axum HTTP server inside the Tauri process
//! and opens a native window pointing at it. Enabled via `--features desktop`.

use std::sync::Arc;

use anyhow::Result;
use tauri::Manager;

use crate::api::AppState;

/// Tauri desktop entry. Starts the embedded axum server on a random localhost
/// port, then opens a native window loading that URL. The web-only build
/// (`cargo build`) skips this entirely and goes through `async_main` instead.
pub fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "rcode=info,axum=warn".into()),
        )
        .init();

    tracing::info!("{}", crate::sandbox::status_line());

    tauri::Builder::default()
        .setup(|app| {
            // On Android, dirs::home_dir() returns None or "/", so we must
            // redirect .rcode to the app-private data directory. On desktop
            // platforms the OS home dir works fine and we leave it alone.
            #[cfg(target_os = "android")]
            {
                use tauri::Manager;
                let data_dir = app.path().app_data_dir()
                    .map_err(|e| anyhow::anyhow!("app_data_dir: {e}"))?;
                let rcode_home = data_dir.join(".rcode");
                let workspace = data_dir.join("workspace");
                std::fs::create_dir_all(&rcode_home)?;
                std::fs::create_dir_all(&workspace)?;
                // These are read by build_app_state() → user_config_dir() and
                // the RCODE_WORKSPACE fallback in main.rs.
                std::env::set_var("RCODE_HOME", &rcode_home);
                std::env::set_var("RCODE_WORKSPACE", &workspace);
                tracing::info!("android: RCODE_HOME={}", rcode_home.display());
            }

            // Build the shared AppState (config DBs, sessions, plugins) — same
            // path as the web entry, just synchronous here because setup is
            // not async.
            let state = crate::build_app_state()?;

            // Bind to a random localhost port so there's never a conflict with
            // a running web-mode instance or another desktop window.
            let port = tauri::async_runtime::block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let port = listener.local_addr()?.port();
                // Background catch-up for the session full-text index.
                crate::api::warm_search_index(state.clone()).await;
                // Spawn the axum server in the background; it lives for the
                // lifetime of the Tauri app process.
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = axum::serve(listener, crate::api::router(state)).await {
                        tracing::error!("embedded axum server error: {e}");
                    }
                });
                Ok::<u16, anyhow::Error>(port)
            })?;

            tracing::info!("rcode desktop -> http://127.0.0.1:{port}");

            // Create the main window pointing at the embedded server. Using
            // WebviewUrl::External lets the webview load the axum-served pages
            // directly (same HTML/JS/SSE as the browser version).
            let url = tauri::Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
            tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::External(url))
                .title("rcode · Coding Agent")
                .inner_size(1280.0, 800.0)
                .min_inner_size(768.0, 500.0)
                .resizable(true)
                .center()
                .build()?;

            Ok(())
        })
        .on_window_event(|window, event| {
            // When the last window closes, the Tauri runtime exits, which
            // drops the spawned axum task. Log for diagnostics.
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                tracing::info!("window {} closing", window.label());
            }
        })
        .run(tauri::generate_context!())
        .map_err(|e| anyhow::anyhow!("tauri runtime error: {e}"))?;

    Ok(())
}