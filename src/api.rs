//! HTTP + SSE surface. Static assets are compiled into the binary so the
//! server works from any working directory.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::anyhow;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response, sse::Event, sse::KeepAlive, sse::Sse};
use axum::{Json, Router, routing::get};
use futures_util::Stream;
use serde_json::{Value, json};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::events::EventBus;
use crate::protocol::{
    ApproveRequest, ConfigPatch, ConfigView, CreateSessionRequest, PathQuery, PromptRequest,
    RenameSessionRequest, SessionMeta, SinceQuery, WireEvent, now_ms,
};
use crate::session::{Session, SharedConfig, SharedFlag};
use crate::store::Store;

pub struct AppState {
    pub store: Store,
    pub config: SharedConfig,
    pub auto_approve: SharedFlag,
    pub sessions: RwLock<HashMap<String, Arc<Session>>>,
    pub addr: String,
}

impl AppState {
    pub async fn workspace_path(&self) -> PathBuf {
        PathBuf::from(self.config.read().await.workspace.clone())
    }
}

pub type SharedState = Arc<AppState>;

#[derive(Debug)]
pub struct ApiError(anyhow::Error);

impl From<anyhow::Error> for ApiError {
    fn from(value: anyhow::Error) -> Self {
        Self(value)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("{:#}", self.0) })),
        )
            .into_response()
    }
}

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/style.css", get(app_css))
        .route("/api/config", get(get_config).put(put_config))
        .route(
            "/api/sessions",
            get(list_sessions).post(create_session),
        )
        .route(
            "/api/sessions/{id}",
            axum::routing::put(rename_session).delete(delete_session),
        )
        .route("/api/sessions/{id}/events", get(sse_events))
        .route("/api/sessions/{id}/prompt", axum::routing::post(post_prompt))
        .route("/api/sessions/{id}/cancel", axum::routing::post(post_cancel))
        .route("/api/sessions/{id}/approve", axum::routing::post(post_approve))
        .route("/api/sessions/{id}/diffs", get(get_diffs))
        .route("/api/workspace/tree", get(get_tree))
        .route("/api/workspace/file", get(get_file))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// static assets
// ---------------------------------------------------------------------------

async fn index() -> Html<&'static str> {
    Html(include_str!("../web/index.html"))
}

async fn app_js() -> Response {
    (
        [("content-type", "application/javascript; charset=utf-8")],
        include_str!("../web/app.js"),
    )
        .into_response()
}

async fn app_css() -> Response {
    (
        [("content-type", "text/css; charset=utf-8")],
        include_str!("../web/style.css"),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// config
// ---------------------------------------------------------------------------

async fn get_config(State(state): State<SharedState>) -> Json<ConfigView> {
    let cfg = state.config.read().await.clone();
    Json(ConfigView::from_config(&cfg, &state.addr))
}

async fn put_config(
    State(state): State<SharedState>,
    Json(patch): Json<ConfigPatch>,
) -> Result<Json<ConfigView>, ApiError> {
    let cfg = {
        let mut guard = state.config.write().await;
        if let Some(v) = patch.provider {
            guard.provider = v;
        }
        if let Some(v) = patch.model_id {
            guard.model_id = v;
        }
        if let Some(v) = patch.base_url {
            guard.base_url = v;
        }
        if let Some(v) = patch.workspace {
            if !v.trim().is_empty() {
                guard.workspace = v;
            }
        }
        if let Some(v) = patch.system_prompt {
            guard.system_prompt = v;
        }
        if let Some(v) = patch.auto_approve {
            guard.auto_approve = v;
        }
        if let Some(key) = patch.api_key {
            if key == "-" {
                guard.api_key.clear();
            } else if !key.is_empty() {
                guard.api_key = key;
            }
        }
        guard.clone()
    };
    state.store.save_config(&cfg)?;
    state
        .auto_approve
        .store(cfg.auto_approve, Ordering::Relaxed);
    let sessions = state.sessions.read().await;
    for session in sessions.values() {
        session.invalidate().await;
    }
    Ok(Json(ConfigView::from_config(&cfg, &state.addr)))
}

// ---------------------------------------------------------------------------
// sessions
// ---------------------------------------------------------------------------

async fn find_session(state: &SharedState, id: &str) -> Result<Arc<Session>, ApiError> {
    state
        .sessions
        .read()
        .await
        .get(id)
        .cloned()
        .ok_or_else(|| ApiError(anyhow!("会话 {id} 不存在")))
}

async fn list_sessions(State(state): State<SharedState>) -> Json<Value> {
    Json(json!({ "sessions": state.store.list_sessions() }))
}

async fn create_session(
    State(state): State<SharedState>,
    Json(req): Json<CreateSessionRequest>,
) -> Result<Json<Value>, ApiError> {
    let cfg = state.config.read().await.clone();
    let meta = SessionMeta {
        id: format!("s-{}", Uuid::new_v4().simple()),
        title: req.title.unwrap_or_else(|| "新会话".into()),
        created_at: now_ms(),
        provider: cfg.provider.clone(),
        model: if cfg.provider == "faux" {
            "faux-script".into()
        } else {
            cfg.model_id.clone()
        },
        workspace: cfg.workspace.clone(),
    };
    state.store.save_meta(&meta)?;
    let session = Session::new(
        state.store.clone(),
        meta.clone(),
        state.config.clone(),
        state.auto_approve.clone(),
    );
    session.bus.emit(
        "session_created",
        json!({ "title": meta.title, "workspace": meta.workspace }),
    );
    state
        .sessions
        .write()
        .await
        .insert(meta.id.clone(), session);
    Ok(Json(json!(meta)))
}

async fn rename_session(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<RenameSessionRequest>,
) -> Result<Json<Value>, ApiError> {
    let title: String = req.title.trim().chars().take(80).collect();
    if title.is_empty() {
        return Err(ApiError(anyhow!("会话名称不能为空")));
    }
    let session = find_session(&state, &id).await?;
    session.rename(title.clone());
    let mut meta = session.meta.clone();
    meta.title = title;
    Ok(Json(json!(meta)))
}

async fn delete_session(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.write().await.remove(&id);
    if let Some(session) = session.as_ref() {
        // Abort first: a running agent's tail events would otherwise recreate
        // events.jsonl / messages.json after the directory was removed.
        session.cancel().await;
        for _ in 0..100 {
            if !session.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        session.bus.mark_deleted();
    }
    state.store.delete_session(&id)?;
    Ok(Json(json!({ "ok": true })))
}

fn short_title(text: &str) -> String {
    let clean: String = text
        .lines()
        .next()
        .unwrap_or(text)
        .chars()
        .take(26)
        .collect();
    if clean.is_empty() {
        "新会话".into()
    } else {
        clean
    }
}

async fn post_prompt(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<PromptRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id).await?;
    let text = req.text.trim().to_string();
    if text.is_empty() {
        return Err(ApiError(anyhow!("消息不能为空")));
    }
    if session.is_running() {
        return Err(ApiError(anyhow!("该会话正在运行中，请先等待或点击中断")));
    }
    if session.current_title() == "新会话" {
        session.rename(short_title(&text));
    }
    let runner = session.clone();
    tokio::spawn(async move {
        if let Err(err) = runner.run_prompt(text).await {
            runner
                .bus
                .emit("error", json!({ "message": format!("{err:#}") }));
            runner
                .bus
                .emit("status", json!({ "state": "idle", "text": "空闲" }));
        }
    });
    Ok(Json(json!({ "ok": true })))
}

async fn post_cancel(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id).await?;
    session.cancel().await;
    Ok(Json(json!({ "ok": true })))
}

async fn post_approve(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<ApproveRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id).await?;
    let resolved = session
        .approvals
        .resolve(&req.request_id, req.allow);
    Ok(Json(json!({ "ok": resolved })))
}

async fn get_diffs(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let session = find_session(&state, &id).await?;
    let diffs: Vec<Value> = session
        .bus
        .history_since(0)
        .into_iter()
        .filter(|e| e.kind == "diff")
        .map(|e| json!({ "seq": e.seq, "ts": e.ts, "payload": e.payload }))
        .collect();
    Ok(Json(json!({ "diffs": diffs })))
}

// ---------------------------------------------------------------------------
// SSE: replay from `?since=seq`, then live events
// ---------------------------------------------------------------------------

fn sse_event(event: &WireEvent) -> Event {
    Event::default()
        .event(event.kind.clone())
        .id(event.seq.to_string())
        .data(serde_json::to_string(event).unwrap_or_default())
}

async fn sse_events(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(query): Query<SinceQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let session = find_session(&state, &id).await?;
    let running_at_replay = session.is_running();
    let bus: Arc<EventBus> = session.bus.clone();
    let since = query.since.unwrap_or(0);

    let stream = async_stream::stream! {
        let mut rx = bus.tx.subscribe(); // subscribe before replay to avoid gaps
        let mut last = since;
        for event in bus.history_since(since) {
            last = event.seq;
            yield Ok::<_, Infallible>(sse_event(&event));
        }
        // Marks the replay→live boundary so the UI can settle its run state.
        yield Ok(Event::default()
            .event("replay_end")
            .data(json!({
                "type": "replay_end",
                "payload": { "running": running_at_replay }
            }).to_string()));
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.tick().await;
        loop {
            tokio::select! {
                received = rx.recv() => {
                    match received {
                        Ok(event) => {
                            if event.seq > last {
                                last = event.seq;
                                yield Ok(sse_event(&event));
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            for event in bus.history_since(last) {
                                if event.seq > last {
                                    last = event.seq;
                                    yield Ok(sse_event(&event));
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = heartbeat.tick() => {
                    yield Ok(Event::default().comment("ping"));
                }
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    ))
}

// ---------------------------------------------------------------------------
// workspace
// ---------------------------------------------------------------------------

async fn get_tree(
    State(state): State<SharedState>,
    Query(query): Query<PathQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    Ok(Json(crate::workspace::tree(
        &workspace,
        query.path.as_deref(),
    )?))
}

async fn get_file(
    State(state): State<SharedState>,
    Query(query): Query<PathQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = state.workspace_path().await;
    let path = query.path.ok_or_else(|| ApiError(anyhow!("缺少 path 参数")))?;
    Ok(Json(crate::workspace::read_file(&workspace, &path)?))
}
