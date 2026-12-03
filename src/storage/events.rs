//! Broadcast + append-only event log, approval broker and tool timings.
//!
//! Every event is persisted *before* it is broadcast, so an SSE client that
//! reconnects with `?since=<seq>` can replay the exact same stream.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::{broadcast, oneshot};

use crate::protocol::WireEvent;
use crate::store::WorkspaceDb;

const BROADCAST_CAPACITY: usize = 512;

pub struct EventBus {
    pub tx: broadcast::Sender<WireEvent>,
    seq: AtomicU64,
    store: Arc<WorkspaceDb>,
    session_id: String,
    /// Once a session is deleted, its still-running task must not write new
    /// `events` / `messages` rows for the removed session id.
    deleted: AtomicBool,
    /// Silent mode: `emit` returns the event but does not persist it to the
    /// store nor broadcast it. Used by the post-run memory-summary agent so a
    /// background summarization never pollutes the visible session stream.
    silent: AtomicBool,
}

impl EventBus {
    pub fn open(store: Arc<WorkspaceDb>, session_id: &str) -> Self {
        let (tx, _rx) = broadcast::channel(BROADCAST_CAPACITY);
        let last = store.last_seq(session_id).unwrap_or(0);
        Self {
            tx,
            seq: AtomicU64::new(last),
            store,
            session_id: session_id.to_string(),
            deleted: AtomicBool::new(false),
            silent: AtomicBool::new(false),
        }
    }

    /// A bus that never persists or broadcasts events (memory-summary runs).
    pub fn open_silent(session_id: &str) -> Self {
        let (tx, _rx) = broadcast::channel(BROADCAST_CAPACITY);
        // A silent bus has no store handle; emit() short-circuits on `silent`.
        Self {
            tx,
            seq: AtomicU64::new(0),
            store: Arc::new(WorkspaceDb::inert()),
            session_id: session_id.to_string(),
            deleted: AtomicBool::new(false),
            silent: AtomicBool::new(true),
        }
    }

    pub fn set_silent(&self, value: bool) {
        self.silent.store(value, Ordering::SeqCst);
    }

    pub fn is_silent(&self) -> bool {
        self.silent.load(Ordering::SeqCst)
    }

    /// The session this bus writes to — used by context-stats to read the
    /// matching transcript without threading an extra id parameter.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn mark_deleted(&self) {
        self.deleted.store(true, Ordering::SeqCst);
    }

    pub fn is_deleted(&self) -> bool {
        self.deleted.load(Ordering::SeqCst)
    }

    pub fn emit(&self, kind: impl Into<String>, payload: Value) -> WireEvent {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let event = WireEvent::new(seq, kind, payload);
        if self.is_deleted() || self.is_silent() {
            return event;
        }
        // Writes are serialized by the DB connection mutex; the row key
        // (session_id, seq) keeps the stream append-only and seq-ordered.
        if let Err(err) = self.store.append_event(&self.session_id, &event) {
            tracing::warn!("event insert failed: {err:#}");
        }
        // No subscribers is normal (browser tab closed), so errors are ignored.
        let _ = self.tx.send(event.clone());
        event
    }

    pub fn history_since(&self, since: u64) -> Vec<WireEvent> {
        self.store
            .read_events(&self.session_id, since)
            .unwrap_or_default()
    }
}

/// Pending "allow this tool call?" requests, keyed by request id. The guarded
/// tool awaits a oneshot; the Web UI resolves it through POST /approve.
#[derive(Default)]
pub struct ApprovalBroker {
    pending: Mutex<HashMap<String, oneshot::Sender<bool>>>,
}

impl ApprovalBroker {
    pub fn register(&self, id: &str) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), tx);
        rx
    }

    pub fn resolve(&self, id: &str, allow: bool) -> bool {
        let sender = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        match sender {
            Some(tx) => tx.send(allow).is_ok(),
            None => false,
        }
    }

    pub fn reject_all(&self) {
        let pending: Vec<_> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (_, tx) in pending {
            let _ = tx.send(false);
        }
    }
}

/// Pending "answer this user question" requests, keyed by request id. The
/// `ask_user_question` tool awaits a oneshot; the Web UI resolves it through
/// POST /answer with a JSON answers array. `Value::Null` means cancelled /
/// interrupted (mirrors a dropped approval), which the tool turns into a
/// graceful tool result instead of an error.
#[derive(Default)]
pub struct QuestionBroker {
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
}

impl QuestionBroker {
    pub fn register(&self, id: &str) -> oneshot::Receiver<Value> {
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), tx);
        rx
    }

    /// Deliver the answers array. Returns false when no such pending question
    /// (already answered, timed out, or a stale replay card).
    pub fn resolve(&self, id: &str, answers: Value) -> bool {
        let sender = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        match sender {
            Some(tx) => tx.send(answers).is_ok(),
            None => false,
        }
    }

    /// Cancel/reject every pending question (task interrupted or session
    /// deleted). Sending Null wakes each tool so it can settle its card.
    pub fn reject_all(&self) {
        let pending: Vec<_> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (_, tx) in pending {
            let _ = tx.send(Value::Null);
        }
    }
}

/// Tool call start timestamps, used to show per-call duration in the timeline.
#[derive(Default)]
pub struct ToolTimings {
    starts: Mutex<HashMap<String, i64>>,
}

impl ToolTimings {
    pub fn start(&self, id: &str) {
        self.starts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), crate::protocol::now_ms());
    }

    pub fn finish(&self, id: &str) -> u64 {
        let started = self
            .starts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        started
            .map(|t| (crate::protocol::now_ms() - t).max(0) as u64)
            .unwrap_or(0)
    }
}

pub type SharedBus = Arc<EventBus>;
pub type SharedApprovals = Arc<ApprovalBroker>;
pub type SharedQuestions = Arc<QuestionBroker>;
