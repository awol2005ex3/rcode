//! Nudge — when the tiered compaction offers a fold (ported from acp-kernel's
//! `decideNudge`), plus the cross-turn `mNNNNN` ref map.
//!
//! The legacy mode triggers on one 80 % gate. The tiered mode instead follows a
//! growth cadence:
//!
//! * usage must be at least `compact_nudge_min_usage` (45 % by default);
//! * the transcript must have grown by `compact_nudge_growth_tokens` since the
//!   last fold, bounded to [20K, min(50K, 45 % of the configured growth)] so the
//!   cadence never starves on a small window and never waits forever on a big
//!   one. The floor deliberately does NOT scale with the window
//!   (acp-kernel #379/#380: a window-scaled floor turns a 1M window into a
//!   "compress once an hour" policy);
//! * at or above `compact_emergency_usage` (75 %) the cadence is bypassed —
//!   pressure alone is the signal.
//!
//! Two bypasses guard against the two failure modes acp-kernel had to fix:
//! * **first sight** (#194): a restored / imported transcript arrives already
//!   full. Waiting for a full growth floor would leave it stuck; the first
//!   look at a session with ≥ one floor of foldable content folds right away.
//! * **unanswered offer**: if the model ignores an offer, it is not repeated
//!   until the transcript grows again (otherwise every turn re-offers the same
//!   fold).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use serde_json::json;

use crate::agent::compaction::{self, estimate_messages_tokens};
use crate::protocol::AppConfig;
use crate::store::WorkspaceDb;

pub const MODE_TIERED: &str = "tiered";

pub fn mode_is_tiered(cfg: &AppConfig) -> bool {
    cfg.compaction_mode.trim() == MODE_TIERED
}

/// Clamp the growth cadence into its documented band.
pub fn growth_floor(configured: u64) -> u64 {
    configured.clamp(20_000, 50_000)
}

/// One nudge decision: whether to fold now, and why (for the status line).
#[derive(Debug, Clone, PartialEq)]
pub struct NudgeDecision {
    pub should_fold: bool,
    /// "pressure" | "growth" | "first-sight" | "quiet"
    pub reason: &'static str,
    pub usage: f64,
    pub pending_tokens: u64,
    pub growth: i64,
    pub floor: u64,
}

/// Decide whether this turn should fold. `baseline_tokens` is the transcript
/// size recorded at the last fold (or `None` on first sight); `foldable_tokens`
/// is how much a fold could reclaim (messages before the preserved tail).
pub fn decide(
    cfg: &AppConfig,
    transcript_tokens: u64,
    foldable_tokens: u64,
    baseline_tokens: Option<u64>,
    offer_pending: bool,
    window: u64,
) -> NudgeDecision {
    let usage = if window == 0 {
        0.0
    } else {
        transcript_tokens as f64 / window as f64
    };
    let floor = growth_floor(cfg.compact_nudge_growth_tokens);
    let growth = baseline_tokens
        .map(|baseline| transcript_tokens as i64 - baseline as i64)
        .unwrap_or(0);
    let mut decision = NudgeDecision {
        should_fold: false,
        reason: "quiet",
        usage,
        pending_tokens: foldable_tokens,
        growth,
        floor,
    };
    // Nothing worth folding: the preserved tail already covers the transcript,
    // or the foldable part is below the minimum.
    if foldable_tokens < compaction::MIN_FOLD_TOKENS {
        return decision;
    }
    if usage >= cfg.compact_emergency_usage {
        decision.should_fold = true;
        decision.reason = "pressure";
        return decision;
    }
    if usage < cfg.compact_nudge_min_usage {
        return decision;
    }
    // An unanswered offer waits for new growth.
    if offer_pending {
        return decision;
    }
    let first_sight = baseline_tokens.is_none() && foldable_tokens >= floor;
    if first_sight {
        decision.should_fold = true;
        decision.reason = "first-sight";
        return decision;
    }
    if growth.max(0) as u64 >= floor {
        decision.should_fold = true;
        decision.reason = "growth";
    }
    decision
}

// ---------------------------------------------------------------------------
// Foldable range selection
// ---------------------------------------------------------------------------

/// Index of the first message kept verbatim (`messages[keep_from..]`), or
/// `None` when there is nothing worth folding. Walks back from the tail until
/// the retained window holds at least `retain_tokens` AND
/// `preserve_messages`; the boundary never splits an assistant tool call from
/// its result (a `ToolResult` at the boundary pulls its pair into the tail).
/// The first user message is never folded (it is pinned in the view).
pub fn select_keep_from(
    messages: &[rpi_agent::AgentMessage],
    retain_tokens: u64,
    preserve_messages: usize,
) -> Option<usize> {
    use rpi_agent::AgentMessage;
    if messages.is_empty() {
        return None;
    }
    let len = messages.len();
    // At least one message always stays verbatim: a fold that reaches the end
    // would leave the model with a checkpoint and nothing to answer.
    let preserve_messages = preserve_messages.max(1);
    if len <= preserve_messages.min(len) {
        return None;
    }
    // Tokens of the tail `[from..len)` — the part kept verbatim.
    let tail_tokens = |from: usize| -> u64 {
        messages[from..].iter().map(compaction::estimate_message_tokens).sum()
    };
    // Keep at least `preserve_messages` messages, and more while they fit in
    // `retain_tokens`. The minimum is a hard floor: the latest request/answer
    // must always be visible, even when they alone exceed the budget.
    let pinned = messages
        .iter()
        .position(|m| matches!(m, AgentMessage::User(_)))
        .unwrap_or(0);
    let mut keep_from = len - preserve_messages.min(len);
    while keep_from > 0 && tail_tokens(keep_from - 1) <= retain_tokens {
        keep_from -= 1;
    }
    // A boundary resting on a tool result means its tool call would sit in the
    // folded region and the request would be rejected; pull the pair into the
    // tail instead. Backing off to 0 means nothing can be folded.
    // The boundary is the first KEPT message. If it lands inside a tool
    // call/result run, move it to the nearest preceding user turn: the tail
    // then starts at a clean turn boundary, and a fold never separates a call
    // from its result. A long run of tool results is exactly the case this
    // protects (folding half a run would leave dangling results).
    if keep_from < len && matches!(messages[keep_from], AgentMessage::ToolResult(_)) {
        let turn_start = messages[..keep_from]
            .iter()
            .rposition(|m| matches!(m, AgentMessage::User(_)));
        let Some(turn_start) = turn_start else {
            return None;
        };
        if turn_start <= pinned {
            return None;
        }
        keep_from = turn_start;
    }
    // Keep the pinned first user message (and anything before it) out of the
    // folded range: the view renders it verbatim anyway.
    // Never fold the very last message (see the floor above).
    keep_from = keep_from.min(len - 1);
    if keep_from <= pinned {
        return None;
    }
    // The pair back-off may have swallowed the whole tail: a fold is only worth
    // it when the remaining transcript still leaves something in the tail.
    if len - keep_from == 0 {
        return None;
    }
    Some(keep_from)
}

/// Tokens a fold of `messages[..keep_from]` would reclaim.
pub fn foldable_tokens(messages: &[rpi_agent::AgentMessage], keep_from: Option<usize>) -> u64 {
    match keep_from {
        Some(keep_from) => estimate_messages_tokens(&messages[..keep_from]),
        None => 0,
    }
}

/// Status payload for a nudge event (structured, so the context panel can
/// chart offers vs. accepted folds without parsing prose).
pub fn nudge_event(decision: &NudgeDecision, tokens: u64) -> serde_json::Value {
    json!({
        "reason": decision.reason,
        "usage": (decision.usage * 1000.0).round() / 10.0,
        "pending_tokens": decision.pending_tokens,
        "growth": decision.growth,
        "floor": decision.floor,
        "tokens": tokens,
    })
}

// ---------------------------------------------------------------------------
// Cross-turn message refs
// ---------------------------------------------------------------------------

/// Raw transcript index → `mNNNNN` ref. Stored once per message in
/// `compaction_ref` so folding never renumbers a message the model already
/// saw: a ref that has been cited in a summary must keep pointing at the same
/// message even after earlier messages are removed from the transcript.
///
/// Keying is per session and per position in the *full* transcript (index),
/// not per content: positions never move (folds replace rows only via the view,
/// and hard truncation resets the map with the transcript).
#[derive(Default)]
pub struct RefMap {
    session_id: String,
    /// index → ref
    by_index: RwLock<HashMap<usize, String>>,
}

impl RefMap {
    pub fn load(store: &WorkspaceDb, session_id: &str) -> Self {
        let mut by_index = HashMap::new();
        if let Ok(rows) = store.list_refs(session_id) {
            for (index, reference) in rows {
                by_index.insert(index, reference);
            }
        }
        Self {
            session_id: session_id.to_string(),
            by_index: RwLock::new(by_index),
        }
    }

    /// Ref for `index`, minted and persisted on first use. Minting is stable:
    /// an existing ref is always returned as-is.
    pub fn ensure(&self, store: &WorkspaceDb, index: usize) -> String {
        if let Some(reference) = self.by_index.read().ok().and_then(|m| m.get(&index).cloned()) {
            return reference;
        }
        let reference = compaction::ref_for(index);
        if let Ok(mut map) = self.by_index.write() {
            map.entry(index).or_insert_with(|| reference.clone());
        }
        let _ = store.save_ref(&self.session_id, index, &reference);
        reference
    }

    pub fn len(&self) -> usize {
        self.by_index.read().map(|m| m.len()).unwrap_or(0)
    }
}

pub type SharedRefMap = Arc<RefMap>;
