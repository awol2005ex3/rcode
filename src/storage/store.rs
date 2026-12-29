//! SQLite storage.
//!
//! Two databases, deliberately separated by scope:
//!
//!   * `~/.rcode/config.sqlite` — user-global config:
//!       `models` (multiple selectable model profiles),
//!       `workspaces` (multiple selectable workspaces),
//!       `config` (misc key/value settings).
//!   * `<workspace>/.rcode/workspace.sqlite` — per-workspace data:
//!       `session` (session metadata), `events` (one row per wire event),
//!       `messages` (one row per `AgentMessage`).
//!
//! No JSON files are written under `.rcode/`. Every session's event stream is
//! still append-only and seq-ordered; `EventBus` owns the seq counter and the
//! DB stores it as `(session_id, seq)` primary key.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use rpi_agent::AgentMessage;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::AuthConfig;
use crate::protocol::{
    AppConfig, CapabilityVersion, DEFAULT_COMPACTION_RETAIN_RATIO, DEFAULT_COMPACTION_THRESHOLD_RATIO,
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_MAX_TOKENS, DEFAULT_RETRY_INTERVAL_SECS,
    DEFAULT_RETRY_MAX_ATTEMPTS, DEFAULT_ROLE_ID, DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
    DEFAULT_SYSTEM_PROMPT, LEGACY_SYSTEM_PROMPT, MEMORY_SCOPE_GLOBAL, MEMORY_SCOPE_WORKSPACE,
    MemoryRecord, ModelConfig, ModelView, RoleConfig, SessionMeta, WorkspaceConfig, WireEvent,
    builtin_roles, clamp_compaction_ratio, clamp_max_tokens, clamp_retry_attempts,
    clamp_retry_interval_secs, clamp_timeout_secs, now_ms,
};

/// Read a timeout from the `config` KV table, falling back on a missing or
/// malformed value and clamping it into a usable range.
fn timeout_from_kv(kv: &HashMap<String, String>, key: &str, fallback: u64) -> u64 {
    kv.get(key)
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| clamp_timeout_secs(value, fallback))
        .unwrap_or(fallback)
}

/// Read the per-request output budget from the `config` KV table.
fn max_tokens_from_kv(kv: &HashMap<String, String>) -> u32 {
    kv.get("max_tokens")
        .and_then(|value| value.parse::<u32>().ok())
        .map(clamp_max_tokens)
        .unwrap_or(DEFAULT_MAX_TOKENS)
}

fn retry_attempts_from_kv(kv: &HashMap<String, String>) -> u32 {
    kv.get("retry_max_attempts")
        .and_then(|value| value.parse::<u32>().ok())
        .map(clamp_retry_attempts)
        .unwrap_or(DEFAULT_RETRY_MAX_ATTEMPTS)
}

fn retry_interval_from_kv(kv: &HashMap<String, String>) -> u64 {
    kv.get("retry_interval_secs")
        .and_then(|value| value.parse::<u64>().ok())
        .map(clamp_retry_interval_secs)
        .unwrap_or(DEFAULT_RETRY_INTERVAL_SECS)
}

fn compaction_ratio_from_kv(kv: &HashMap<String, String>, key: &str, fallback: f64) -> f64 {
    kv.get(key)
        .and_then(|value| value.parse::<f64>().ok())
        .map(|value| clamp_compaction_ratio(value, fallback))
        .unwrap_or(fallback)
}

fn compaction_enabled_from_kv(kv: &HashMap<String, String>) -> bool {
    match kv.get("compaction_enabled") {
        // Absent key keeps the default (enabled) — older DBs upgrade silently.
        None => true,
        Some(v) => v == "true" || v == "1",
    }
}


/// Tiered-compaction settings, read from the global `config` KV table. Absent
/// keys keep the defaults, so older DBs upgrade without a migration.
fn tiered_compaction_from_kv(kv: &HashMap<String, String>) -> TieredCompactionKv {
    use crate::protocol::*;
    let f = |key: &str, fallback: f64| {
        kv.get(key)
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(fallback)
    };
    let u = |key: &str, fallback: u64| {
        kv.get(key)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(fallback)
    };
    let b = |key: &str, fallback: bool| match kv.get(key) {
        None => fallback,
        Some(v) => v == "true" || v == "1",
    };
    TieredCompactionKv {
        compaction_mode: kv
            .get("compaction_mode")
            .and_then(|v| normalize_compaction_mode(v))
            .unwrap_or_else(|| DEFAULT_COMPACTION_MODE.to_string()),
        ccr_enabled: b("ccr_enabled", DEFAULT_CCR_ENABLED),
        ccr_min_tool_tokens: u("ccr_min_tool_tokens", DEFAULT_CCR_MIN_TOOL_TOKENS),
        ccr_inline_tokens: u("ccr_inline_tokens", DEFAULT_CCR_INLINE_TOKENS),
        compact_nudge_min_usage: f("compact_nudge_min_usage", DEFAULT_COMPACT_NUDGE_MIN_USAGE),
        compact_nudge_growth_tokens: u(
            "compact_nudge_growth_tokens",
            DEFAULT_COMPACT_NUDGE_GROWTH_TOKENS,
        ),
        compact_emergency_usage: f("compact_emergency_usage", DEFAULT_COMPACT_EMERGENCY_USAGE),
        compact_preserve_recent_messages: u(
            "compact_preserve_recent_messages",
            DEFAULT_COMPACT_PRESERVE_RECENT_MESSAGES as u64,
        ) as usize,
        compact_preserve_recent_tokens: u(
            "compact_preserve_recent_tokens",
            DEFAULT_COMPACT_PRESERVE_RECENT_TOKENS,
        ),
        compact_promotion_threshold: u(
            "compact_promotion_threshold",
            DEFAULT_COMPACT_PROMOTION_THRESHOLD as u64,
        ) as u32,
        compact_min_old_gen_blocks: u(
            "compact_min_old_gen_blocks",
            DEFAULT_COMPACT_MIN_OLD_GEN_BLOCKS as u64,
        ) as u32,
    }
}

struct TieredCompactionKv {
    compaction_mode: String,
    ccr_enabled: bool,
    ccr_min_tool_tokens: u64,
    ccr_inline_tokens: u64,
    compact_nudge_min_usage: f64,
    compact_nudge_growth_tokens: u64,
    compact_emergency_usage: f64,
    compact_preserve_recent_messages: usize,
    compact_preserve_recent_tokens: u64,
    compact_promotion_threshold: u32,
    compact_min_old_gen_blocks: u32,
}

impl TieredCompactionKv {
    fn apply(self, out: &mut AppConfig) {
        out.compaction_mode = self.compaction_mode;
        out.ccr_enabled = self.ccr_enabled;
        out.ccr_min_tool_tokens = self.ccr_min_tool_tokens;
        out.ccr_inline_tokens = self.ccr_inline_tokens;
        out.compact_nudge_min_usage = self.compact_nudge_min_usage;
        out.compact_nudge_growth_tokens = self.compact_nudge_growth_tokens;
        out.compact_emergency_usage = self.compact_emergency_usage;
        out.compact_preserve_recent_messages = self.compact_preserve_recent_messages;
        out.compact_preserve_recent_tokens = self.compact_preserve_recent_tokens;
        out.compact_promotion_threshold = self.compact_promotion_threshold;
        out.compact_min_old_gen_blocks = self.compact_min_old_gen_blocks;
    }
}

/// Read the master memory switch from the global `config` KV table. Absent key
/// defaults to enabled so existing installs upgrade silently.
fn memory_enabled_from_kv(kv: &HashMap<String, String>) -> bool {
    match kv.get("memory_enabled") {
        None => true,
        Some(v) => v == "true" || v == "1",
    }
}

/// Read the sub-agent master switch. Absent key defaults to disabled.
fn subagent_enabled_from_kv(kv: &HashMap<String, String>) -> bool {
    match kv.get("subagent_enabled") {
        None => false,
        Some(v) => v == "true" || v == "1",
    }
}

/// Read the embedding subsystem config from the global `config` KV table.
/// Absent / invalid JSON falls back to the default (enabled, one model).
fn embedding_config_from_kv(kv: &HashMap<String, String>) -> crate::protocol::EmbeddingConfig {
    match kv.get("embedding_config") {
        Some(v) => serde_json::from_str(v).unwrap_or_default(),
        None => crate::protocol::EmbeddingConfig::default(),
    }
}

/// Read the multi-agent ACP config from the global `config` KV table.
/// On a DB written by the old single-agent version, seed one profile from
/// `acp_command` / `acp_args` / `acp_timeout_secs` so existing installs upgrade
/// without losing their config.
fn acp_config_from_kv(kv: &HashMap<String, String>) -> crate::protocol::AcpConfig {
    let enabled = kv
        .get("acp_enabled")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    let mut cfg = match kv.get("acp_config") {
        Some(raw) => serde_json::from_str::<crate::protocol::AcpConfig>(raw).unwrap_or_default(),
        None => {
            let mut cfg = crate::protocol::AcpConfig::default();
            if let Some(agent) = cfg.agents.first_mut() {
                agent.command = kv.get("acp_command").cloned().unwrap_or_default();
                agent.args = parse_acp_args(kv.get("acp_args"));
                agent.timeout_secs = kv
                    .get("acp_timeout_secs")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            }
            cfg
        }
    };
    cfg.enabled = enabled;
    cfg.normalize();
    cfg
}

/// Serialise an f32 slice to little-endian bytes for the `embedding` BLOB.
fn f32s_to_blob(vec: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vec.len() * 4);
    for f in vec {
        bytes.extend_from_slice(&f.to_le_bytes());
    }
    bytes
}

/// Decode a stored `embedding` BLOB back into `Option<Vec<f32>>`. Returns
/// `None` for a NULL / empty column, and `None` (dropping a stale vector) when
/// the stored byte length disagrees with `dim` — a corrupt or truncated vector
/// must never be compared as if it were valid.
fn embedding_from_blob(blob: Option<Vec<u8>>, dim: usize) -> Option<Vec<f32>> {
    let bytes = blob?;
    if bytes.is_empty() || dim == 0 || bytes.len() != dim * 4 {
        return None;
    }
    let mut vec = Vec::with_capacity(dim);
    for chunk in bytes.chunks_exact(4) {
        vec.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Some(vec)
}

/// An older install predates semantic embeddings on memories; add the three
/// columns in place (defaulting to no vector) without touching existing rows.
/// `embedding` holds the raw little-endian f32 bytes, with the producing model
/// id and dimension stored alongside so a later model switch can reject a
/// stale vector instead of mis-comparing vectors of different lengths.
fn ensure_memory_embedding_columns(conn: &Connection) -> Result<()> {
    let has_embedding: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('memory') WHERE name='embedding'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_embedding == 0 {
        conn.execute("ALTER TABLE memory ADD COLUMN embedding BLOB", [])?;
        conn.execute(
            "ALTER TABLE memory ADD COLUMN embedding_model TEXT NOT NULL DEFAULT ''",
            [],
        )?;
        conn.execute(
            "ALTER TABLE memory ADD COLUMN embedding_dim INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

/// A workspace DB created before capability versioning predates the
/// `active_version` column. `CREATE TABLE IF NOT EXISTS` cannot add it, so
/// patch the two tables in place; version tables themselves are covered by the
/// schema batch above.
/// `bench_run` gained `variant_json` after the first release; add it to older
/// databases the same way as the usage columns.
fn ensure_bench_run_columns(conn: &Connection) -> Result<()> {
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('bench_run') WHERE name='variant_json'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if exists == 0 {
        conn.execute(
            "ALTER TABLE bench_run ADD COLUMN variant_json TEXT NOT NULL DEFAULT '{}'",
            [],
        )
        .with_context(|| "add bench_run.variant_json")?;
    }
    Ok(())
}

/// `CREATE TABLE IF NOT EXISTS` cannot add the usage columns to a
/// `bench_result` table created by an earlier build, so add them explicitly.
fn ensure_bench_usage_columns(conn: &Connection) -> Result<()> {
    const COLS: [(&str, &str); 7] = [
        ("input_tokens", "INTEGER NOT NULL DEFAULT 0"),
        ("output_tokens", "INTEGER NOT NULL DEFAULT 0"),
        ("cache_read_tokens", "INTEGER NOT NULL DEFAULT 0"),
        ("total_tokens", "INTEGER NOT NULL DEFAULT 0"),
        ("turns", "INTEGER NOT NULL DEFAULT 0"),
        ("tool_calls", "INTEGER NOT NULL DEFAULT 0"),
        ("usage_reported", "INTEGER NOT NULL DEFAULT 0"),
    ];
    for (name, decl) in COLS {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('bench_result') WHERE name=?1",
                params![name],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if exists == 0 {
            conn.execute(&format!("ALTER TABLE bench_result ADD COLUMN {name} {decl}"), [])
                .with_context(|| format!("add bench_result.{name}"))?;
        }
    }
    Ok(())
}

fn ensure_workspace_capability_columns(conn: &Connection) -> Result<()> {
    for table in ["mcp", "skills"] {
        let has_version: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name='active_version'",
                params![table],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_version == 0 {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN active_version INTEGER NOT NULL DEFAULT 1"),
                [],
            )
            .with_context(|| format!("migrate {table} to versioned capabilities"))?;
        }
    }
    // Rows created by a pre-versioning build need a v1 snapshot, otherwise
    // their history is empty and rollback has nothing to point at.
    let now = crate::protocol::now_ms();
    let mcps: Vec<(String, String)> = conn
        .prepare("SELECT id,config FROM mcp WHERE id NOT IN (SELECT mcp_id FROM mcp_versions)")
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        })
        .unwrap_or_default();
    for (id, config) in mcps {
        conn.execute(
            "INSERT INTO mcp_versions (mcp_id,version,note,created_at,created_by) VALUES (?1,1,'初始版本',?2,'migration')",
            params![id, now],
        )?;
        conn.execute(
            "INSERT INTO mcp_version_config (mcp_id,version,config) VALUES (?1,1,?2)",
            params![id, config],
        )?;
    }
    let skills: Vec<(String, String)> = conn
        .prepare("SELECT id,body FROM skills WHERE id NOT IN (SELECT skill_id FROM skill_versions)")
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        })
        .unwrap_or_default();
    for (id, body) in skills {
        conn.execute(
            "INSERT INTO skill_versions (skill_id,version,note,created_at,created_by) VALUES (?1,1,'初始版本',?2,'migration')",
            params![id, now],
        )?;
        conn.execute(
            "INSERT INTO skill_version_body (skill_id,version,body) VALUES (?1,1,?2)",
            params![id, body],
        )?;
    }
    Ok(())
}

pub fn user_config_dir() -> Result<PathBuf> {
    // RCODE_HOME (set by the Tauri desktop/mobile entry) takes precedence so
    // Android uses its app-private data dir instead of the non-existent $HOME.
    if let Ok(dir) = std::env::var("RCODE_HOME") {
        return Ok(PathBuf::from(dir));
    }
    let home = dirs::home_dir().context("cannot resolve the OS user home directory")?;
    Ok(home.join(".rcode"))
}

fn lock<'a>(conn: &'a Arc<Mutex<Connection>>) -> MutexGuard<'a, Connection> {
    conn.lock().unwrap_or_else(|e| e.into_inner())
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

/// Insert a memory row. `scope` is enforced by the caller (GlobalDb always
/// writes "global", WorkspaceDb always "workspace"); the id is generated here
/// if the record does not carry one yet.
fn memory_save_conn(conn: &Connection, rec: &MemoryRecord) -> Result<()> {
    let id = if rec.id.trim().is_empty() {
        new_id("mem")
    } else {
        rec.id.clone()
    };
    // Store the vector as raw little-endian f32 bytes; `None` -> NULL. The
    // model id + dim travel alongside so a later switch can reject a stale
    // vector of a different length instead of mis-comparing it.
    let embedding_blob: Option<Vec<u8>> = rec
        .embedding
        .as_ref()
        .map(|v| f32s_to_blob(v));
    conn.execute(
        "INSERT INTO memory (id,scope,kind,title,content,keywords,session_id,created_at,expires_at,hits,embedding,embedding_model,embedding_dim)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
         ON CONFLICT(id) DO UPDATE SET
           scope=excluded.scope, kind=excluded.kind, title=excluded.title,
           content=excluded.content, keywords=excluded.keywords,
           session_id=excluded.session_id, expires_at=excluded.expires_at,
           embedding=excluded.embedding, embedding_model=excluded.embedding_model,
           embedding_dim=excluded.embedding_dim",
        params![
            id,
            rec.scope,
            rec.kind,
            rec.title,
            rec.content,
            rec.keywords,
            rec.session_id,
            rec.created_at,
            rec.expires_at,
            rec.hits,
            embedding_blob,
            rec.embedding_model,
            rec.embedding_dim as i64,
        ],
    )?;
    Ok(())
}

/// Map a `memory` row into a `MemoryRecord`.
fn row_to_memory(r: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRecord> {
    let embedding_dim: i64 = r.get(12)?;
    Ok(MemoryRecord {
        id: r.get(0)?,
        scope: r.get(1)?,
        kind: r.get(2)?,
        title: r.get(3)?,
        content: r.get(4)?,
        keywords: r.get(5)?,
        session_id: r.get(6)?,
        created_at: r.get(7)?,
        expires_at: r.get(8)?,
        hits: r.get(9)?,
        embedding: embedding_from_blob(r.get(10)?, embedding_dim as usize),
        embedding_model: r.get(11)?,
        embedding_dim: embedding_dim as usize,
    })
}

const MEMORY_COLUMNS: &str = "id,scope,kind,title,content,keywords,session_id,created_at,expires_at,hits,embedding,embedding_model,embedding_dim";

/// RAG-style keyword relevance: score a memory against a user prompt.
///
/// Relevance is scored (not a boolean match) so results can be ranked by how
/// strongly they relate to the prompt:
///   * each stored keyword appearing in the prompt text is a strong hit (+10);
///   * each prompt token also found in the memory title is a medium hit (+3);
///   * each prompt token also found in the memory body is a weak hit (+1).
/// A score of 0 means the memory shares nothing with the prompt and is dropped.
const SCORE_KEYWORD_HIT: i32 = 10;
const SCORE_TITLE_HIT: i32 = 3;
const SCORE_BODY_HIT: i32 = 1;
/// Minimum relevance to recall a memory. A lone body hit (+1) is too weak to
/// prove relevance on its own (a common word like "bash" can appear in many
/// bodies); only a title hit or a keyword hit clears this bar. This keeps the
/// recall precise instead of flooding context with coincidental substring hits.
const MIN_RELEVANCE_SCORE: i32 = SCORE_TITLE_HIT;

/// Split text into lowercase tokens: runs of letters/digits (keeps CJK words
/// whole) separated by whitespace and punctuation. This is a light, dependency-
/// free tokenizer that works for both English words and Chinese keyword phrases.
fn memory_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Score how relevant `rec` is to the prompt. `query_tokens` is the tokenized
/// prompt; `query_lower` is the lowercased raw prompt for substring keyword hits.
fn memory_relevance(rec: &MemoryRecord, query_tokens: &[String], query_lower: &str) -> i32 {
    if query_lower.is_empty() {
        return 0;
    }
    let mut score = 0i32;
    // Strong hits: a stored keyword appearing verbatim in the prompt.
    for kw in rec.keywords.split(',').map(str::trim).filter(|k| !k.is_empty()) {
        let kw = kw.to_lowercase();
        if !kw.is_empty() && query_lower.contains(&kw) {
            score += SCORE_KEYWORD_HIT;
        }
    }
    let title = rec.title.to_lowercase();
    let body = rec.content.to_lowercase();
    // Medium / weak hits: prompt tokens found in the title or body.
    for tok in query_tokens {
        if tok.len() < 2 {
            continue; // single-char tokens are too noisy to weight
        }
        if title.contains(tok.as_str()) {
            score += SCORE_TITLE_HIT;
        }
        if body.contains(tok.as_str()) {
            score += SCORE_BODY_HIT;
        }
    }
    score
}

/// Search unexpired memories, ranked by RAG-style relevance to the prompt.
/// `limit` caps how many of the top-scoring memories are returned; expired rows
/// are always excluded. Results are ordered by relevance (desc) then by newest
/// creation (desc) as a tie-break.
/// Cosine similarity of two equal-length vectors; `None` when lengths differ
/// or either is empty (not comparable). Kept local to the store so the storage
/// layer never depends on the agent layer.
pub(crate) fn cosine_similarity(a: &[f32], b: &[f32]) -> Option<f64> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for i in 0..a.len() {
        let x = a[i] as f64;
        let y = b[i] as f64;
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        return Some(0.0);
    }
    Some(dot / (na.sqrt() * nb.sqrt()))
}

/// Semantic floor for recalling a vector-ranked memory. Cosine similarity of a
/// truly unrelated pair of dense text vectors is typically near 0.0–0.2, while
/// a related pair lands well above ~0.3; 0.25 is a conservative cut that keeps
/// loosely-related memories without flooding context with coincidental hits.
const MIN_SEMANTIC_SIMILARITY: f64 = 0.25;

/// Core retrieval used by both the agent's `memory_search` tool and the
/// automatic pre-prompt recall. Returns memories ranked by relevance to
/// `query`:
///
/// * When `query_vector` is `Some` and contains a comparable (same model +
///   dimension) vector, memories are ranked semantically by cosine similarity.
///   A memory whose stored vector came from a different model, or is absent,
///   is skipped in semantic mode (never mis-compared) — but is still recalled
///   by the lexical fallback below when that runs.
/// * When `query_vector` is `None`, or nothing clears the semantic floor, the
///   keyword scorer runs as a fallback so recall stays usable offline.
fn memory_search_conn_with_vector(
    conn: &Connection,
    query: &str,
    limit: usize,
    query_vector: Option<(&str, usize, &[f32])>, // (model id, dim, vector)
) -> Result<Vec<MemoryRecord>> {
    let now = now_ms();
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLUMNS} FROM memory
         WHERE (expires_at IS NULL OR expires_at > ?1)"
    ))?;
    // Materialise once so both the semantic pass and the lexical fallback can
    // iterate the same unexpired rows.
    let all: Vec<MemoryRecord> = stmt
        .query_map(params![now], |r| row_to_memory(r))?
        .filter_map(Result::ok)
        .collect();

    if let Some((q_model, q_dim, q_vec)) = query_vector {
        // Semantic mode: cosine-rank every memory that carries a comparable
        // vector (same model + same length). Vectors from another model or a
        // stale dimension are ignored, never mis-compared.
        let mut sem: Vec<(f64, MemoryRecord)> = Vec::new();
        for rec in &all {
            let comparable = rec.embedding_model == q_model
                && rec.embedding_dim == q_dim
                && rec.embedding.is_some();
            if !comparable {
                continue;
            }
            let sim = cosine_similarity(q_vec, rec.embedding.as_deref().unwrap_or(&[]))
                .unwrap_or(0.0);
            if sim >= MIN_SEMANTIC_SIMILARITY {
                sem.push((sim, rec.clone()));
            }
        }
        sem.sort_by(|a, b| {
            b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)
                .then(b.1.created_at.cmp(&a.1.created_at))
        });
        sem.truncate(limit);
        if !sem.is_empty() {
            return Ok(sem.into_iter().map(|(_, rec)| rec).collect());
        }
        // Nothing cleared the semantic floor -> fall through to lexical so a
        // temporarily-broken embedding backend still recalls by keyword.
    }

    // Lexical fallback.
    let query_tokens = memory_tokens(query);
    let query_lower = query.to_lowercase();
    let mut scored: Vec<(i32, MemoryRecord)> = Vec::new();
    for rec in &all {
        let score = memory_relevance(rec, &query_tokens, &query_lower);
        if score >= MIN_RELEVANCE_SCORE {
            scored.push((score, rec.clone()));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.created_at.cmp(&a.1.created_at)));
    scored.truncate(limit);
    Ok(scored.into_iter().map(|(_, rec)| rec).collect())
}

fn memory_search_conn(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<MemoryRecord>> {
    memory_search_conn_with_vector(conn, query, limit, None)
}

/// List unexpired memories (no keyword filter), most recently created first.
/// `scope` restricts to one scope ("global" / "workspace"); `None` returns all.
fn memory_list_conn(conn: &Connection, scope: Option<&str>) -> Result<Vec<MemoryRecord>> {
    let now = now_ms();
    let mut out = Vec::new();
    match scope {
        Some(s) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {MEMORY_COLUMNS} FROM memory
                 WHERE scope=?1 AND (expires_at IS NULL OR expires_at > ?2)
                 ORDER BY created_at DESC"
            ))?;
            let rows = stmt.query_map(params![s, now], |r| row_to_memory(r))?;
            for row in rows {
                out.push(row?);
            }
        }
        None => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {MEMORY_COLUMNS} FROM memory
                 WHERE (expires_at IS NULL OR expires_at > ?1)
                 ORDER BY created_at DESC"
            ))?;
            let rows = stmt.query_map(params![now], |r| row_to_memory(r))?;
            for row in rows {
                out.push(row?);
            }
        }
    }
    Ok(out)
}

/// Delete a memory by id; returns whether a row was actually removed.
fn memory_delete_conn(conn: &Connection, id: &str) -> Result<bool> {
    let n = conn.execute("DELETE FROM memory WHERE id=?1", params![id])?;
    Ok(n > 0)
}

/// Physically delete every expired memory row (expires_at is set and <= now).
/// Returns how many rows were removed. Called opportunistically before any
/// memory read/write so stale rows never accumulate or get resurrected.
fn memory_purge_expired_conn(conn: &Connection) -> Result<usize> {
    let now = now_ms();
    let n = conn.execute(
        "DELETE FROM memory WHERE expires_at IS NOT NULL AND expires_at <= ?1",
        params![now],
    )?;
    Ok(n)
}

/// Merge an incoming MCP config over the stored one, honouring the `"-keep"`
/// contract: an `env` / `headers` value equal to `"-keep"` keeps the previously
/// stored secret (the browser never receives the plaintext, so it resends
/// `"-keep"` for unchanged fields). A secret key the browser dropped entirely is
/// also preserved; any other value overwrites.
fn merge_keep(incoming: &Value, stored: &Value) -> Value {
    let mut out = incoming.clone();
    for key in ["env", "headers"] {
        let Some(stored_map) = stored.get(key).and_then(Value::as_object) else {
            continue;
        };
        let has_secret = stored_map
            .values()
            .any(|v| !v.as_str().unwrap_or_default().trim().is_empty());
        if !has_secret {
            continue;
        }
        // Make sure `out` is an object and `out[key]` is an object we can fill
        // with the stored secrets the browser masked.
        if !out.is_object() {
            out = json!({});
        }
        let obj = out.as_object_mut().unwrap();
        let entry = obj
            .entry(key.to_string())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(serde_json::Map::new());
        }
        let map = entry.as_object_mut().unwrap();
        for (k, v) in stored_map {
            let stored_secret = v.as_str().unwrap_or_default();
            let incoming_value = map.get(k).and_then(Value::as_str);
            if incoming_value == Some("-keep") || incoming_value.is_none() {
                map.insert(k.clone(), Value::String(stored_secret.to_string()));
            }
        }
    }
    out
}

fn upsert_kv(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO config (key,value) VALUES (?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Parse the stored `acp_args` value into an argument list.
///
/// Stored as a JSON array when it came from the settings panel; a plain
/// whitespace-separated string is accepted too so the value can be edited by
/// hand in SQLite without breaking the parser.
fn parse_acp_args(raw: Option<&String>) -> Vec<String> {
    let Some(raw) = raw else { return Vec::new() };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) {
        return items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .filter(|s| !s.trim().is_empty())
            .collect();
    }
    trimmed
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

// ---------------------------------------------------------------------------
// global config database
// ---------------------------------------------------------------------------

const SCHEMA_GLOBAL: &str = r#"
CREATE TABLE IF NOT EXISTS models (
  id          TEXT PRIMARY KEY,
  name        TEXT NOT NULL,
  provider    TEXT NOT NULL,
  model_id    TEXT NOT NULL,
  base_url    TEXT NOT NULL DEFAULT '',
  api_key     TEXT NOT NULL DEFAULT '',
  enabled     INTEGER NOT NULL DEFAULT 1,
  supports_vision INTEGER NOT NULL DEFAULT 0,
  reasoning   INTEGER NOT NULL DEFAULT 0,
  min_interval_ms INTEGER NOT NULL DEFAULT 0,
  rpm_per_min REAL NOT NULL DEFAULT 0,
  sort_order  INTEGER NOT NULL DEFAULT 0,
  created_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS workspaces (
  id            TEXT PRIMARY KEY,
  name          TEXT NOT NULL,
  path          TEXT NOT NULL,
  created_at    INTEGER NOT NULL,
  last_used_at  INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS roles (
  id          TEXT PRIMARY KEY,
  name        TEXT NOT NULL,
  prompt      TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  builtin     INTEGER NOT NULL DEFAULT 0,
  sort_order  INTEGER NOT NULL DEFAULT 0,
  created_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS config (
  key    TEXT PRIMARY KEY,
  value  TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS session_owner (
  session_id  TEXT PRIMARY KEY,
  owner       TEXT NOT NULL,
  created_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS mcp (
  id             TEXT PRIMARY KEY,
  name           TEXT NOT NULL,
  config         TEXT NOT NULL,
  enabled        INTEGER NOT NULL DEFAULT 1,
  active_version INTEGER NOT NULL DEFAULT 1,
  updated_at     INTEGER NOT NULL DEFAULT 0,
  created_at     INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS mcp_versions (
  mcp_id     TEXT NOT NULL,
  version    INTEGER NOT NULL,
  note       TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  created_by TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (mcp_id, version)
);
CREATE TABLE IF NOT EXISTS mcp_version_config (
  mcp_id  TEXT NOT NULL,
  version INTEGER NOT NULL,
  config  TEXT NOT NULL,
  PRIMARY KEY (mcp_id, version)
);
CREATE TABLE IF NOT EXISTS skills (
  id             TEXT PRIMARY KEY,
  name           TEXT NOT NULL,
  path           TEXT NOT NULL DEFAULT '',
  description    TEXT NOT NULL DEFAULT '',
  enabled        INTEGER NOT NULL DEFAULT 1,
  active_version INTEGER NOT NULL DEFAULT 1,
  updated_at     INTEGER NOT NULL DEFAULT 0,
  created_at     INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS skill_versions (
  skill_id   TEXT NOT NULL,
  version    INTEGER NOT NULL,
  note       TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  created_by TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (skill_id, version)
);
CREATE TABLE IF NOT EXISTS skill_version_body (
  skill_id   TEXT NOT NULL,
  version    INTEGER NOT NULL,
  body       TEXT NOT NULL,
  PRIMARY KEY (skill_id, version)
);
CREATE TABLE IF NOT EXISTS user_capability (
  username TEXT NOT NULL,
  kind     TEXT NOT NULL,
  cap_id   TEXT NOT NULL,
  allowed  INTEGER NOT NULL DEFAULT 1,
  PRIMARY KEY (username, kind, cap_id)
);
CREATE TABLE IF NOT EXISTS memory (
  id          TEXT PRIMARY KEY,
  scope       TEXT NOT NULL DEFAULT 'workspace',
  kind        TEXT NOT NULL DEFAULT 'pitfall',
  title       TEXT NOT NULL,
  content     TEXT NOT NULL,
  keywords    TEXT NOT NULL DEFAULT '',
  session_id  TEXT NOT NULL DEFAULT '',
  created_at  INTEGER NOT NULL,
  expires_at  INTEGER,
  hits        INTEGER NOT NULL DEFAULT 0,
  embedding   BLOB,
  embedding_model TEXT NOT NULL DEFAULT '',
  embedding_dim   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_memory_scope ON memory(scope);
CREATE INDEX IF NOT EXISTS idx_memory_expires ON memory(expires_at);
"#;

#[derive(Clone)]
pub struct GlobalDb {
    conn: Arc<Mutex<Connection>>,
    pub path: PathBuf,
}

impl GlobalDb {
    /// Open (and seed) the user-global config DB. `default_workspace` is only
    /// used the first time the database is created.
    pub fn open(default_workspace: &Path) -> Result<Self> {
        let dir = user_config_dir()?;
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let path = dir.join("config.sqlite");
        let conn = Connection::open(&path).with_context(|| format!("open {}", path.display()))?;
        conn.execute_batch(SCHEMA_GLOBAL)?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            path,
        };
        db.seed(default_workspace)?;
        Ok(db)
    }

    fn seed(&self, default_workspace: &Path) -> Result<()> {
        let conn = lock(&self.conn);
        // An older install may already have a `roles` table created before the
        // `description` column existed; add it in place without dropping rows.
        let has_desc: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('roles') WHERE name='description'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_desc == 0 {
            conn.execute(
                "ALTER TABLE roles ADD COLUMN description TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        // An older install predates per-model vision support; add the column in
        // place (default off = text-only) without touching existing rows.
        let has_vision: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('models') WHERE name='supports_vision'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_vision == 0 {
            conn.execute(
                "ALTER TABLE models ADD COLUMN supports_vision INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // Reasoning-capable models (DeepSeek-style thinking) need an explicit
        // flag so rpi-ai routes their reasoning_content to the thinking card.
        let has_reasoning: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('models') WHERE name='reasoning'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_reasoning == 0 {
            conn.execute(
                "ALTER TABLE models ADD COLUMN reasoning INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // Per-model call throttle (some endpoints reject bursts). Default 0 /
        // 0 keeps every existing profile unthrottled.
        let has_min_interval: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('models') WHERE name='min_interval_ms'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_min_interval == 0 {
            conn.execute(
                "ALTER TABLE models ADD COLUMN min_interval_ms INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let has_rpm: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('models') WHERE name='rpm_per_min'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_rpm == 0 {
            conn.execute(
                "ALTER TABLE models ADD COLUMN rpm_per_min REAL NOT NULL DEFAULT 0",
                [],
            )?;
        }
        ensure_memory_embedding_columns(&conn)?;
        let model_count: i64 = conn.query_row("SELECT COUNT(*) FROM models", [], |r| r.get(0))?;
        let ws_count: i64 = conn.query_row("SELECT COUNT(*) FROM workspaces", [], |r| r.get(0))?;

        if model_count == 0 {
            conn.execute(
                "INSERT INTO models (id,name,provider,model_id,base_url,api_key,enabled,sort_order,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,1,0,?7)",
                params![
                    "m-faux",
                    "faux · 离线演示",
                    "faux",
                    "faux-script",
                    "",
                    "",
                    now_ms()
                ],
            )?;
            // A real profile is seeded only when the corresponding env vars
            // are present; afterwards config lives exclusively in SQLite.
            let env_key = std::env::var("OPENAI_API_KEY").ok();
            let env_base = std::env::var("OPENAI_BASE_URL").ok();
            let env_model = std::env::var("OPENAI_MODEL").ok();
            if env_key.is_some() || env_base.is_some() || env_model.is_some() {
                let base = env_base.unwrap_or_else(|| "https://api.deepseek.com/v1".into());
                let model = env_model.unwrap_or_else(|| "deepseek-chat".into());
                let key = env_key.unwrap_or_default();
                conn.execute(
                    "INSERT INTO models (id,name,provider,model_id,base_url,api_key,enabled,sort_order,created_at)
                     VALUES (?1,?2,'openai',?3,?4,?5,1,1,?6)",
                    params![new_id("m"), format!("openai · {model}"), model, base, key, now_ms()],
                )?;
            }
            conn.execute(
                "INSERT OR IGNORE INTO config (key,value) VALUES ('active_model_id','m-faux'),
    ('site_title','rcode'),
    ('site_icon','r')",
                [],
            )?;
        }
        if ws_count == 0 {
            let name = default_workspace
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "workspace".into());
            conn.execute(
                "INSERT INTO workspaces (id,name,path,created_at,last_used_at)
                 VALUES (?1,?2,?3,?4,?4)",
                params![
                    new_id("w"),
                    name,
                    default_workspace.to_string_lossy().to_string(),
                    now_ms()
                ],
            )?;
            let wid: String = conn.query_row(
                "SELECT id FROM workspaces ORDER BY created_at LIMIT 1",
                [],
                |r| r.get(0),
            )?;
            conn.execute(
                "INSERT OR IGNORE INTO config (key,value) VALUES ('active_workspace_id',?1),
    ('site_title','rcode'),
    ('site_icon','r')",
                params![wid],
            )?;
        }
        // One-time role migration. An upgraded install has a single
        // `system_prompt` KV value: an untouched legacy prompt becomes the new
        // optimised coding persona, while a customised one is preserved as its
        // own active role so no user text is lost.
        let role_count: i64 = conn.query_row("SELECT COUNT(*) FROM roles", [], |r| r.get(0))?;
        if role_count == 0 {
            for role in builtin_roles() {
                conn.execute(
                    "INSERT INTO roles (id,name,prompt,description,builtin,sort_order,created_at)
                     VALUES (?1,?2,?3,?4,1,?5,?6)",
                    params![role.id, role.name, role.prompt, role.description, role.sort_order, now_ms()],
                )?;
            }
            let legacy_prompt: Option<String> = conn
                .query_row(
                    "SELECT value FROM config WHERE key='system_prompt'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let (active_id, prompt) = match legacy_prompt {
                Some(old) if !old.trim().is_empty() && old != LEGACY_SYSTEM_PROMPT => {
                    conn.execute(
                        "INSERT INTO roles (id,name,prompt,description,builtin,sort_order,created_at)
                         VALUES ('r-custom','自定义',?1,'',0,?2,?3)",
                        params![old, builtin_roles().len() as i64, now_ms()],
                    )?;
                    ("r-custom".to_string(), old)
                }
                _ => (DEFAULT_ROLE_ID.to_string(), DEFAULT_SYSTEM_PROMPT.to_string()),
            };
            upsert_kv(&conn, "active_role_id", &active_id)?;
            upsert_kv(&conn, "site_title", &"rcode".to_string())?;
            upsert_kv(&conn, "site_icon", &"r".to_string())?;
            upsert_kv(&conn, "system_prompt", &prompt)?;
        }
        let has_active_role: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM config WHERE key='active_role_id')",
            [],
            |r| r.get(0),
        )?;
        if !has_active_role {
            let first: String = conn
                .query_row(
                    "SELECT id FROM roles ORDER BY sort_order, created_at LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or_else(|_| DEFAULT_ROLE_ID.to_string());
            upsert_kv(&conn, "active_role_id", &first)?;
        }
        // Regular users inherit the active profile on first boot; afterwards
        // only the admin can change these two keys via the settings panel.
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value)
             SELECT 'user_default_model_id', value FROM config WHERE key='active_model_id'",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value)
             SELECT 'user_default_role_id', value FROM config WHERE key='active_role_id'",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('system_prompt',?1)",
            params![DEFAULT_SYSTEM_PROMPT],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('auto_approve','false')",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('connect_timeout_secs',?1)",
            params![DEFAULT_CONNECT_TIMEOUT_SECS.to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('stream_idle_timeout_secs',?1)",
            params![DEFAULT_STREAM_IDLE_TIMEOUT_SECS.to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('retry_max_attempts',?1)",
            params![DEFAULT_RETRY_MAX_ATTEMPTS.to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('retry_interval_secs',?1)",
            params![DEFAULT_RETRY_INTERVAL_SECS.to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('max_tokens',?1)",
            params![DEFAULT_MAX_TOKENS.to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('proxy_url','')",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('https_proxy','')",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('compaction_enabled','true')",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('compaction_threshold_ratio',?1)",
            params![DEFAULT_COMPACTION_THRESHOLD_RATIO.to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('compaction_retain_ratio',?1)",
            params![DEFAULT_COMPACTION_RETAIN_RATIO.to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('memory_enabled','true')",
            [],
        )?;
        // Sub-agent delegation: off by default, one level deep once enabled.
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('subagent_enabled','false')",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('subagent_max_depth',?1)",
            params![crate::protocol::DEFAULT_SUBAGENT_MAX_DEPTH.to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('subagent_timeout_secs',?1)",
            params![crate::protocol::DEFAULT_SUBAGENT_TIMEOUT_SECS.to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('subagent_max_concurrency',?1)",
            params![crate::protocol::DEFAULT_SUBAGENT_MAX_CONCURRENCY.to_string()],
        )?;
        // ACP takeover: off by default; an empty command keeps it inert even
        // when the switch is flipped.
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('acp_enabled',?1)",
            params!["false"],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('acp_command',?1)",
            params![""],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('acp_args',?1)",
            params![""],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO config (key,value) VALUES ('acp_timeout_secs',?1)",
            params![crate::protocol::DEFAULT_ACP_TIMEOUT_SECS.to_string()],
        )?;
        // Auth is off by default so existing installs keep working unchanged.
        let auth = AuthConfig::default();
        let auth_kvs: Vec<(&str, String)> = vec![
            ("auth_enabled", "false".into()),
            ("auth_admin_user", auth.admin_user.clone()),
            ("auth_admin_salt", String::new()),
            ("auth_admin_hash", String::new()),
            ("auth_secret", String::new()),
            ("auth_user_mode", auth.user_mode.clone()),
            ("auth_session_ttl_secs", auth.session_ttl_secs.to_string()),
            ("cas_server_url", String::new()),
            ("cas_login_path", auth.cas_login_path.clone()),
            ("cas_validate_path", auth.cas_validate_path.clone()),
            ("cas_logout_path", auth.cas_logout_path.clone()),
            ("cas_service_path", auth.cas_service_path.clone()),
            ("cas_srcsys", String::new()),
            ("cas_tls_reject", "true".into()),
            // OAuth2 / OIDC single sign-on (auth_user_mode == "oauth2").
            ("oauth2_client_id", String::new()),
            ("oauth2_client_secret", String::new()),
            ("oauth2_authorize_url", String::new()),
            ("oauth2_token_url", String::new()),
            ("oauth2_userinfo_url", String::new()),
            ("oauth2_userinfo_username_field", auth.oauth2_userinfo_username_field.clone()),
            ("oauth2_scope", String::new()),
            ("oauth2_tls_reject", "true".into()),
            ("oauth2_timeout_secs", auth.oauth2_timeout_secs.to_string()),
        ];
        for (key, value) in auth_kvs {
            conn.execute(
                "INSERT OR IGNORE INTO config (key,value) VALUES (?1,?2)",
                params![key, value],
            )?;
        }
        Ok(())
    }

    pub fn models(&self) -> Result<Vec<ModelConfig>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,name,provider,model_id,base_url,api_key,enabled,supports_vision,reasoning,min_interval_ms,rpm_per_min,sort_order,created_at
             FROM models ORDER BY sort_order, created_at",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ModelConfig {
                id: r.get(0)?,
                name: r.get(1)?,
                provider: r.get(2)?,
                model_id: r.get(3)?,
                base_url: r.get(4)?,
                api_key: r.get(5)?,
                enabled: r.get::<_, i64>(6)? != 0,
                supports_vision: r.get::<_, i64>(7)? != 0,
                reasoning: r.get::<_, i64>(8)? != 0,
                min_interval_ms: crate::protocol::clamp_model_min_interval_ms(
                    r.get::<_, i64>(9)? as u64,
                ),
                rpm_per_min: crate::protocol::clamp_model_rpm(r.get(10)?),
                sort_order: r.get(11)?,
                created_at: r.get(12)?,
            })
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    pub fn workspaces(&self) -> Result<Vec<WorkspaceConfig>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,name,path,created_at,last_used_at FROM workspaces ORDER BY created_at",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(WorkspaceConfig {
                id: r.get(0)?,
                name: r.get(1)?,
                path: r.get(2)?,
                created_at: r.get(3)?,
                last_used_at: r.get(4)?,
            })
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    pub fn roles(&self) -> Result<Vec<RoleConfig>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,name,prompt,description,builtin,sort_order,created_at
             FROM roles ORDER BY sort_order, created_at",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(RoleConfig {
                id: r.get(0)?,
                name: r.get(1)?,
                prompt: r.get(2)?,
                description: r.get(3)?,
                builtin: r.get::<_, i64>(4)? != 0,
                sort_order: r.get(5)?,
                created_at: r.get(6)?,
            })
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    /// Resolve the active role id, falling back to the first row when the
    /// stored id points at a role that was deleted.
    pub fn active_role_id(&self) -> Result<String> {
        let roles = self.roles()?;
        let kv = self.config_map()?;
        Ok(kv
            .get("active_role_id")
            .filter(|id| roles.iter().any(|r| &r.id == *id))
            .cloned()
            .or_else(|| roles.first().map(|r| r.id.clone()))
            .unwrap_or_default())
    }

    /// The role library + `active_role_id` are the source of truth for the
    /// runtime prompt; `config.system_prompt` is only a compatibility mirror.
    pub fn effective_prompt(&self) -> Result<String> {
        let roles = self.roles()?;
        if roles.is_empty() {
            let kv = self.config_map()?;
            return Ok(kv
                .get("system_prompt")
                .cloned()
                .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.into()));
        }
        let active = self.active_role_id()?;
        Ok(roles
            .iter()
            .find(|r| r.id == active)
            .map(|r| r.prompt.clone())
            .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.into()))
    }

    /// Switch roles: both the id and the mirrored prompt move in one tx.
    pub fn set_active_role(&self, id: &str) -> Result<()> {
        let prompt = self
            .roles()?
            .into_iter()
            .find(|r| r.id == id)
            .map(|r| r.prompt)
            .ok_or_else(|| anyhow::anyhow!("角色 {id} 不存在"))?;
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        upsert_kv(&tx, "active_role_id", id)?;
        upsert_kv(&tx, "system_prompt", &prompt)?;
        tx.commit()?;
        Ok(())
    }

    /// Switch the active model profile; the id must point at an existing row.
    pub fn set_active_model(&self, id: &str) -> Result<()> {
        if !self.models()?.iter().any(|m| m.id == id) {
            anyhow::bail!("模型 {id} 不存在");
        }
        self.set_config("active_model_id", id)
    }

    /// Legacy `/api/config` prompt edit: rewrite the active role row too, so
    /// the library and the runtime projection can never drift apart.
    pub fn set_active_role_prompt(&self, prompt: &str) -> Result<()> {
        let active = self.active_role_id()?;
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        if !active.is_empty() {
            tx.execute(
                "UPDATE roles SET prompt=?2 WHERE id=?1",
                params![active, prompt],
            )?;
        }
        upsert_kv(&tx, "system_prompt", prompt)?;
        tx.commit()?;
        Ok(())
    }

    /// After a wholesale role replacement (or a built-in restore), validate
    /// the active id and refresh the mirrored prompt.
    pub fn normalize_active_role(&self) -> Result<()> {
        let roles = self.roles()?;
        if roles.is_empty() {
            return Ok(());
        }
        let kv = self.config_map()?;
        let active = kv
            .get("active_role_id")
            .filter(|id| roles.iter().any(|r| &r.id == *id))
            .cloned()
            .or_else(|| roles.first().map(|r| r.id.clone()))
            .unwrap_or_default();
        let prompt = roles
            .iter()
            .find(|r| r.id == active)
            .map(|r| r.prompt.clone())
            .unwrap_or_default();
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        upsert_kv(&tx, "active_role_id", &active)?;
        upsert_kv(&tx, "system_prompt", &prompt)?;
        tx.commit()?;
        Ok(())
    }

    /// Re-add deleted built-ins and reset edited built-in prompts/names.
    /// Custom roles are left untouched.
    pub fn restore_builtin_roles(&self) -> Result<()> {
        {
            let mut conn = lock(&self.conn);
            let tx = conn.transaction()?;
            for role in builtin_roles() {
                tx.execute(
                    "INSERT INTO roles (id,name,prompt,description,builtin,sort_order,created_at)
                     VALUES (?1,?2,?3,?4,1,?5,?6)
                     ON CONFLICT(id) DO UPDATE SET
                       name=excluded.name, prompt=excluded.prompt,
                       description=excluded.description,
                       builtin=1, sort_order=excluded.sort_order",
                    params![role.id, role.name, role.prompt, role.description, role.sort_order, now_ms()],
                )?;
            }
            tx.commit()?;
        }
        self.normalize_active_role()
    }

    pub fn config_map(&self) -> Result<HashMap<String, String>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare("SELECT key,value FROM config")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    pub fn set_config(&self, key: &str, value: &str) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "INSERT INTO config (key,value) VALUES (?1,?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Persist the whole ACP profile list and mirror the active profile into
    /// the legacy `acp_*` keys so mixed-version readers stay consistent.
    pub fn set_acp_config(&self, cfg: &crate::protocol::AcpConfig) -> Result<()> {
        let encoded = serde_json::to_string(cfg)?;
        self.set_config("acp_config", &encoded)?;
        self.set_config("acp_enabled", &cfg.enabled.to_string())?;
        if let Some(active) = cfg.active() {
            self.set_config("acp_command", active.command.trim())?;
            self.set_config("acp_args", &serde_json::to_string(&active.args)?)?;
            self.set_config(
                "acp_timeout_secs",
                &crate::protocol::clamp_acp_timeout_secs(active.timeout_secs).to_string(),
            )?;
        }
        Ok(())
    }

    /// Validated model/role forced on regular CAS users. Deleted ids fall back
    /// to the admin's active ids so a settings edit can never leave a user
    /// with an unresolvable profile.
    pub fn user_default_ids(&self) -> Result<(String, String)> {
        let kv = self.config_map()?;
        let models = self.models()?;
        let roles = self.roles()?;
        let (admin_model, _) = self.active_ids()?;
        let model_id = kv
            .get("user_default_model_id")
            .filter(|id| models.iter().any(|m| &m.id == *id))
            .cloned()
            .unwrap_or(admin_model);
        let admin_role = self.active_role_id()?;
        let role_id = kv
            .get("user_default_role_id")
            .filter(|id| roles.iter().any(|r| &r.id == *id))
            .cloned()
            .unwrap_or(admin_role);
        Ok((model_id, role_id))
    }

    /// Persist validated user defaults (called after a whole-settings replace
    /// or a built-in role restore).
    pub fn normalize_user_defaults(&self) -> Result<()> {
        let (model_id, role_id) = self.user_default_ids()?;
        self.set_config("user_default_model_id", &model_id)?;
        self.set_config("user_default_role_id", &role_id)?;
        Ok(())
    }

    /// Prompt assigned to regular users, from the `roles` table like the
    /// admin's prompt — the mirrored KV value is never the source of truth.
    pub fn effective_prompt_for_user(&self) -> Result<String> {
        let roles = self.roles()?;
        let (_, role_id) = self.user_default_ids()?;
        if roles.is_empty() {
            let kv = self.config_map()?;
            return Ok(kv
                .get("system_prompt")
                .cloned()
                .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.into()));
        }
        Ok(roles
            .iter()
            .find(|r| r.id == role_id)
            .map(|r| r.prompt.clone())
            .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.into()))
    }

    /// Resolve the currently selected model + workspace + misc settings into
    /// the runtime-facing `AppConfig` (kept so `Session` does not depend on DB).
    pub fn effective_config(&self) -> Result<AppConfig> {
        self.effective_config_resolved(false)
    }

    /// Same projection, but model and role come from the admin-configured
    /// defaults for regular users. All other settings (timeouts, retries,
    /// compaction, approval) stay global.
    pub fn effective_config_for_user(&self) -> Result<AppConfig> {
        self.effective_config_resolved(true)
    }

    /// The global projection with the model block swapped for one specific
    /// registry entry. Benchmark runs use this to evaluate any configured
    /// model without touching the globally active one.
    pub fn effective_config_with_model(&self, model_registry_id: &str) -> Result<AppConfig> {
        let model = self
            .models()?
            .into_iter()
            .find(|m| m.id == model_registry_id)
            .ok_or_else(|| anyhow::anyhow!("模型不存在：{model_registry_id}"))?;
        let mut out = self.effective_config()?;
        out.provider = model.provider;
        out.model_id = model.model_id;
        out.base_url = model.base_url;
        out.api_key = model.api_key;
        out.supports_vision = model.supports_vision;
        out.reasoning = model.reasoning;
        out.min_interval_ms = model.min_interval_ms;
        out.rpm_per_min = model.rpm_per_min;
        Ok(out)
    }

    fn effective_config_resolved(&self, for_regular_user: bool) -> Result<AppConfig> {
        let mut out = AppConfig::default();
        let kv = self.config_map()?;
        let models = self.models()?;
        let workspaces = self.workspaces()?;

        let active_model: Option<String> = if for_regular_user {
            let (model_id, _) = self.user_default_ids()?;
            Some(model_id)
        } else {
            kv.get("active_model_id").cloned()
        };
        let model = active_model
            .as_ref()
            .and_then(|id| models.iter().find(|m| &m.id == id))
            .or_else(|| models.first());
        if let Some(m) = model {
            out.provider = m.provider.clone();
            out.model_id = m.model_id.clone();
            out.base_url = m.base_url.clone();
            out.api_key = m.api_key.clone();
            out.supports_vision = m.supports_vision;
            out.reasoning = m.reasoning;
            out.min_interval_ms = m.min_interval_ms;
            out.rpm_per_min = m.rpm_per_min;
        }
        let active_ws = kv.get("active_workspace_id");
        let ws = active_ws
            .and_then(|id| workspaces.iter().find(|w| &w.id == id))
            .or_else(|| workspaces.first());
        if let Some(w) = ws {
            out.workspace = w.path.clone();
        }
        // Roles + active id own the prompt; the KV row is only a mirror for
        // legacy clients, so resolve from the role table instead.
        out.system_prompt = if for_regular_user {
            self.effective_prompt_for_user()?
        } else {
            self.effective_prompt()?
        };
        out.auto_approve = kv
            .get("auto_approve")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);
        out.connect_timeout_secs = timeout_from_kv(
            &kv,
            "connect_timeout_secs",
            DEFAULT_CONNECT_TIMEOUT_SECS,
        );
        out.stream_idle_timeout_secs = timeout_from_kv(
            &kv,
            "stream_idle_timeout_secs",
            DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
        );
        out.retry_max_attempts = retry_attempts_from_kv(&kv);
        out.retry_interval_secs = retry_interval_from_kv(&kv);
        out.max_tokens = max_tokens_from_kv(&kv);
        out.proxy_url = kv.get("proxy_url").cloned().unwrap_or_default();
        out.https_proxy = kv.get("https_proxy").cloned().unwrap_or_default();
        out.compaction_enabled = compaction_enabled_from_kv(&kv);
        out.compaction_threshold_ratio = compaction_ratio_from_kv(
            &kv,
            "compaction_threshold_ratio",
            DEFAULT_COMPACTION_THRESHOLD_RATIO,
        );
        out.compaction_retain_ratio = compaction_ratio_from_kv(
            &kv,
            "compaction_retain_ratio",
            DEFAULT_COMPACTION_RETAIN_RATIO,
        );
        tiered_compaction_from_kv(&kv).apply(&mut out);
        out.memory_enabled = memory_enabled_from_kv(&kv);
        out.embedding = embedding_config_from_kv(&kv);
        out.subagent_enabled = subagent_enabled_from_kv(&kv);
        out.subagent_max_depth = crate::protocol::clamp_subagent_depth(
            kv.get("subagent_max_depth")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(crate::protocol::DEFAULT_SUBAGENT_MAX_DEPTH),
        );
        out.subagent_timeout_secs = crate::protocol::clamp_subagent_timeout_secs(
            kv.get("subagent_timeout_secs")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(crate::protocol::DEFAULT_SUBAGENT_TIMEOUT_SECS),
        );
        out.subagent_max_concurrency = crate::protocol::clamp_subagent_concurrency(
            kv.get("subagent_max_concurrency")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(crate::protocol::DEFAULT_SUBAGENT_MAX_CONCURRENCY),
        );
        let acp = acp_config_from_kv(&kv);
        out.acp_enabled = acp.enabled;
        out.acp_command = acp.active().map(|a| a.command.clone()).unwrap_or_default();
        out.acp_args = acp
            .active()
            .map(|a| a.args.clone())
            .unwrap_or_default();
        out.acp_timeout_secs = crate::protocol::clamp_acp_timeout_secs(
            acp.active().map(|a| a.timeout_secs).unwrap_or(0),
        );
        out.acp_config = acp;
        Ok(out)
    }

    pub fn active_ids(&self) -> Result<(String, String)> {
        let kv = self.config_map()?;
        let models = self.models()?;
        let workspaces = self.workspaces()?;
        let model_id = kv
            .get("active_model_id")
            .filter(|id| models.iter().any(|m| &m.id == *id))
            .cloned()
            .or_else(|| models.first().map(|m| m.id.clone()))
            .unwrap_or_default();
        let workspace_id = kv
            .get("active_workspace_id")
            .filter(|id| workspaces.iter().any(|w| &w.id == *id))
            .cloned()
            .or_else(|| workspaces.first().map(|w| w.id.clone()))
            .unwrap_or_default();
        Ok((model_id, workspace_id))
    }

    pub fn settings_view(&self) -> Result<crate::protocol::SettingsView> {
        let kv = self.config_map()?;
        let (active_model_id, active_workspace_id) = self.active_ids()?;
        let (user_model_id, user_role_id) = self.user_default_ids()?;
        let tiered = tiered_compaction_from_kv(&kv);
        let acp = acp_config_from_kv(&kv);
        Ok(crate::protocol::SettingsView {
            models: self.models()?.iter().map(ModelView::from_config).collect(),
            workspaces: self.workspaces()?,
            roles: self.roles()?,
            active_model_id,
            active_workspace_id,
            active_role_id: self.active_role_id()?,
            user_default_model_id: user_model_id,
            user_default_role_id: user_role_id,
            system_prompt: self.effective_prompt()?,
            auto_approve: kv
                .get("auto_approve")
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false),
            connect_timeout_secs: timeout_from_kv(
                &kv,
                "connect_timeout_secs",
                DEFAULT_CONNECT_TIMEOUT_SECS,
            ),
            stream_idle_timeout_secs: timeout_from_kv(
                &kv,
                "stream_idle_timeout_secs",
                DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ),
            retry_max_attempts: retry_attempts_from_kv(&kv),
            retry_interval_secs: retry_interval_from_kv(&kv),
            max_tokens: max_tokens_from_kv(&kv),
            proxy_url: kv.get("proxy_url").cloned().unwrap_or_default(),
            https_proxy: kv.get("https_proxy").cloned().unwrap_or_default(),
            compaction_enabled: compaction_enabled_from_kv(&kv),
            compaction_threshold_ratio: compaction_ratio_from_kv(
                &kv,
                "compaction_threshold_ratio",
                DEFAULT_COMPACTION_THRESHOLD_RATIO,
            ),
            compaction_retain_ratio: compaction_ratio_from_kv(
                &kv,
                "compaction_retain_ratio",
                DEFAULT_COMPACTION_RETAIN_RATIO,
            ),
            compaction_mode: tiered.compaction_mode,
            ccr_enabled: tiered.ccr_enabled,
            ccr_min_tool_tokens: tiered.ccr_min_tool_tokens,
            ccr_inline_tokens: tiered.ccr_inline_tokens,
            compact_nudge_min_usage: tiered.compact_nudge_min_usage,
            compact_nudge_growth_tokens: tiered.compact_nudge_growth_tokens,
            compact_emergency_usage: tiered.compact_emergency_usage,
            compact_preserve_recent_messages: tiered.compact_preserve_recent_messages,
            compact_preserve_recent_tokens: tiered.compact_preserve_recent_tokens,
            compact_promotion_threshold: tiered.compact_promotion_threshold,
            compact_min_old_gen_blocks: tiered.compact_min_old_gen_blocks,
            site_title: kv
                .get("site_title")
                .filter(|v| !v.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| "rcode".to_string()),
            site_icon: kv
                .get("site_icon")
                .filter(|v| !v.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| "r".to_string()),
            memory_enabled: memory_enabled_from_kv(&kv),
            embedding: embedding_config_from_kv(&kv),
            subagent_enabled: subagent_enabled_from_kv(&kv),
            subagent_max_depth: crate::protocol::clamp_subagent_depth(
                kv.get("subagent_max_depth")
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(crate::protocol::DEFAULT_SUBAGENT_MAX_DEPTH),
            ),
            subagent_timeout_secs: crate::protocol::clamp_subagent_timeout_secs(
                kv.get("subagent_timeout_secs")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(crate::protocol::DEFAULT_SUBAGENT_TIMEOUT_SECS),
            ),
            subagent_max_concurrency: crate::protocol::clamp_subagent_concurrency(
                kv.get("subagent_max_concurrency")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(crate::protocol::DEFAULT_SUBAGENT_MAX_CONCURRENCY),
            ),
            acp_enabled: acp.enabled,
            acp_command: acp.active().map(|a| a.command.clone()).unwrap_or_default(),
            acp_args: acp.active().map(|a| a.args.clone()).unwrap_or_default(),
            acp_timeout_secs: crate::protocol::clamp_acp_timeout_secs(
                acp.active().map(|a| a.timeout_secs).unwrap_or(0),
            ),
            acp_config: acp,
        })
    }

    /// Whole-settings replacement in one transaction. An empty `api_key` keeps
    /// the stored key (the browser never receives plaintext), `"-"` clears it,
    /// and `"@<id>"` copies the key of another model — that is how the settings
    /// panel clones a profile without ever handling the secret.
    pub fn replace_settings(
        &self,
        models: Vec<ModelConfig>,
        workspaces: Vec<WorkspaceConfig>,
        roles: Option<Vec<RoleConfig>>,
        kv: HashMap<String, String>,
    ) -> Result<()> {
        if models.is_empty() {
            bail!("至少需要一个模型配置");
        }
        if workspaces.is_empty() {
            bail!("至少需要一个工作区");
        }
        if let Some(roles) = &roles {
            if roles.is_empty() {
                bail!("至少需要一个角色");
            }
        }
        let old_keys: HashMap<String, String> = self
            .models()?
            .into_iter()
            .map(|m| (m.id, m.api_key))
            .collect();
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM models", [])?;
        for (i, mut m) in models.into_iter().enumerate() {
            if m.id.trim().is_empty() {
                m.id = new_id("m");
            }
            if m.name.trim().is_empty() {
                m.name = format!("模型 {}", i + 1);
            }
            if m.api_key.is_empty() {
                m.api_key = old_keys.get(&m.id).cloned().unwrap_or_default();
            } else if m.api_key == "-" {
                m.api_key.clear();
            } else if let Some(src) = m.api_key.strip_prefix('@').map(str::to_string) {
                m.api_key = old_keys.get(&src).cloned().unwrap_or_default();
            }
            if m.created_at == 0 {
                m.created_at = now_ms();
            }
            m.min_interval_ms = crate::protocol::clamp_model_min_interval_ms(m.min_interval_ms);
            m.rpm_per_min = crate::protocol::clamp_model_rpm(m.rpm_per_min);
            tx.execute(
                "INSERT INTO models (id,name,provider,model_id,base_url,api_key,enabled,supports_vision,reasoning,min_interval_ms,rpm_per_min,sort_order,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    m.id, m.name, m.provider, m.model_id, m.base_url, m.api_key,
                    i64::from(m.enabled), i64::from(m.supports_vision),
                    i64::from(m.reasoning), m.min_interval_ms as i64, m.rpm_per_min,
                    i as i64, m.created_at
                ],
            )?;
        }
        tx.execute("DELETE FROM workspaces", [])?;
        for (i, mut w) in workspaces.into_iter().enumerate() {
            if w.id.trim().is_empty() {
                w.id = new_id("w");
            }
            if w.name.trim().is_empty() {
                w.name = format!("工作区 {}", i + 1);
            }
            w.path = w.path.trim().to_string();
            if w.path.is_empty() {
                bail!("工作区路径不能为空");
            }
            if w.created_at == 0 {
                w.created_at = now_ms();
            }
            tx.execute(
                "INSERT INTO workspaces (id,name,path,created_at,last_used_at)
                 VALUES (?1,?2,?3,?4,?5)",
                params![w.id, w.name, w.path, w.created_at, w.last_used_at],
            )?;
        }
        if let Some(roles) = roles {
            tx.execute("DELETE FROM roles", [])?;
            for (i, mut role) in roles.into_iter().enumerate() {
                if role.id.trim().is_empty() {
                    role.id = new_id("r");
                }
                if role.name.trim().is_empty() {
                    role.name = format!("角色 {}", i + 1);
                }
                if role.prompt.trim().is_empty() {
                    role.prompt = DEFAULT_SYSTEM_PROMPT.into();
                }
                if role.created_at == 0 {
                    role.created_at = now_ms();
                }
                tx.execute(
                    "INSERT INTO roles (id,name,prompt,description,builtin,sort_order,created_at)
                     VALUES (?1,?2,?3,?4,?5,?6,?7)",
                    params![
                        role.id,
                        role.name,
                        role.prompt,
                        role.description,
                        i64::from(role.builtin),
                        i as i64,
                        role.created_at
                    ],
                )?;
            }
        }
        for (key, value) in kv {
            upsert_kv(&tx, &key, &value)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn workspace_by_id(&self, id: &str) -> Result<Option<WorkspaceConfig>> {
        Ok(self.workspaces()?.into_iter().find(|w| w.id == id))
    }

    /// Register a workspace row if none with the given path exists. Used to
    /// lazily materialise a regular user's locked `/tmp/<user>/workspace`.
    /// Returns the existing or new config.
    pub fn ensure_workspace(&self, path: &Path, name: &str) -> Result<WorkspaceConfig> {
        let path_s = path.to_string_lossy().to_string();
        if let Some(w) = self.workspaces()?.into_iter().find(|w| w.path == path_s) {
            return Ok(w);
        }
        let w = WorkspaceConfig {
            id: new_id("w"),
            name: name.to_string(),
            path: path_s,
            created_at: now_ms(),
            last_used_at: 0,
        };
        self.set_workspace(&w)?;
        Ok(w)
    }

    pub fn set_workspace(&self, w: &WorkspaceConfig) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "INSERT INTO workspaces (id,name,path,created_at,last_used_at) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, path=excluded.path",
            params![w.id, w.name, w.path, w.created_at, w.last_used_at],
        )?;
        Ok(())
    }

    // ---- auth config (resolved from the config KV table) ----

    pub fn auth_config(&self) -> Result<AuthConfig> {
        let kv = self.config_map()?;
        let get = |k: &str| kv.get(k).cloned().unwrap_or_default();
        let parse_bool = |k: &str, default: bool| match get(k).as_str() {
            "" => default,
            "true" | "1" => true,
            "false" | "0" => false,
            _ => default,
        };
        let parse_u64 = |k: &str, default: u64| get(k).parse::<u64>().unwrap_or(default);
        let d = AuthConfig::default();
        Ok(AuthConfig {
            enabled: parse_bool("auth_enabled", false),
            admin_user: {
                let v = get("auth_admin_user");
                if v.is_empty() { d.admin_user } else { v }
            },
            admin_salt: get("auth_admin_salt"),
            admin_hash: get("auth_admin_hash"),
            secret: get("auth_secret"),
            user_mode: {
                let v = get("auth_user_mode");
                if v.is_empty() { d.user_mode } else { v }
            },
            session_ttl_secs: parse_u64("auth_session_ttl_secs", d.session_ttl_secs),
            cas_server_url: get("cas_server_url"),
            cas_login_path: {
                let v = get("cas_login_path");
                if v.is_empty() { d.cas_login_path } else { v }
            },
            cas_validate_path: {
                let v = get("cas_validate_path");
                if v.is_empty() { d.cas_validate_path } else { v }
            },
            cas_logout_path: {
                let v = get("cas_logout_path");
                if v.is_empty() { d.cas_logout_path } else { v }
            },
            cas_service_path: {
                let v = get("cas_service_path");
                if v.is_empty() { d.cas_service_path } else { v }
            },
            cas_srcsys: get("cas_srcsys"),
            cas_tls_reject: parse_bool("cas_tls_reject", true),
            ldap_server_url: get("ldap_server_url"),
            ldap_bind_dn_template: {
                let v = get("ldap_bind_dn_template");
                if v.is_empty() { d.ldap_bind_dn_template } else { v }
            },
            ldap_use_starttls: parse_bool("ldap_use_starttls", false),
            ldap_tls_reject: parse_bool("ldap_tls_reject", true),
            ldap_timeout_secs: parse_u64("ldap_timeout_secs", 5),
            oauth2_client_id: get("oauth2_client_id"),
            oauth2_client_secret: get("oauth2_client_secret"),
            oauth2_authorize_url: get("oauth2_authorize_url"),
            oauth2_token_url: get("oauth2_token_url"),
            oauth2_userinfo_url: get("oauth2_userinfo_url"),
            oauth2_userinfo_username_field: {
                let v = get("oauth2_userinfo_username_field");
                if v.is_empty() { d.oauth2_userinfo_username_field } else { v }
            },
            oauth2_scope: get("oauth2_scope"),
            oauth2_tls_reject: parse_bool("oauth2_tls_reject", true),
            oauth2_timeout_secs: parse_u64("oauth2_timeout_secs", 10),
        })
    }

    /// Persist auth keys in one transaction. Empty secret/password fields are
    /// written as-is (callers pass the already-resolved values from auth_config
    /// when they want to keep an existing one).
    pub fn set_auth_config(&self, cfg: &AuthConfig) -> Result<()> {
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        let ttl = cfg.session_ttl_secs.to_string();
        let kvs: [(&str, &str); 28] = [
            ("auth_enabled", if cfg.enabled { "true" } else { "false" }),
            ("auth_admin_user", &cfg.admin_user),
            ("auth_admin_salt", &cfg.admin_salt),
            ("auth_admin_hash", &cfg.admin_hash),
            ("auth_secret", &cfg.secret),
            ("auth_user_mode", &cfg.user_mode),
            ("auth_session_ttl_secs", &ttl),
            ("cas_server_url", &cfg.cas_server_url),
            ("cas_login_path", &cfg.cas_login_path),
            ("cas_validate_path", &cfg.cas_validate_path),
            ("cas_logout_path", &cfg.cas_logout_path),
            ("cas_service_path", &cfg.cas_service_path),
            ("cas_srcsys", &cfg.cas_srcsys),
            ("cas_tls_reject", if cfg.cas_tls_reject { "true" } else { "false" }),
            ("ldap_server_url", &cfg.ldap_server_url),
            ("ldap_bind_dn_template", &cfg.ldap_bind_dn_template),
            ("ldap_use_starttls", if cfg.ldap_use_starttls { "true" } else { "false" }),
            ("ldap_tls_reject", if cfg.ldap_tls_reject { "true" } else { "false" }),
            ("ldap_timeout_secs", &cfg.ldap_timeout_secs.to_string()),
            ("oauth2_client_id", &cfg.oauth2_client_id),
            ("oauth2_client_secret", &cfg.oauth2_client_secret),
            ("oauth2_authorize_url", &cfg.oauth2_authorize_url),
            ("oauth2_token_url", &cfg.oauth2_token_url),
            ("oauth2_userinfo_url", &cfg.oauth2_userinfo_url),
            ("oauth2_userinfo_username_field", &cfg.oauth2_userinfo_username_field),
            ("oauth2_scope", &cfg.oauth2_scope),
            ("oauth2_tls_reject", if cfg.oauth2_tls_reject { "true" } else { "false" }),
            ("oauth2_timeout_secs", &cfg.oauth2_timeout_secs.to_string()),
        ];
        for (key, value) in kvs {
            upsert_kv(&tx, key, value)?;
        }
        tx.commit()?;
        Ok(())
    }

    // ---- managed capabilities (MCP / Skills) registry ----

    pub fn mcp_list(&self) -> Result<Vec<crate::protocol::McpEntry>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,name,config,enabled,active_version,updated_at FROM mcp ORDER BY created_at",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?
            .filter_map(Result::ok)
            .filter_map(|(id, name, cfg, enabled, ver, upd)| {
                let config: Value = serde_json::from_str(&cfg).ok()?;
                Some(crate::protocol::McpEntry {
                    id,
                    name,
                    config,
                    source: "managed".to_string(),
                    enabled: enabled != 0,
                    active_version: ver,
                    updated_at: upd,
                })
            })
            .collect();
        Ok(rows)
    }

    /// Insert or update an MCP server, snapshotting `config` as a new version.
    /// `env`/`headers` values equal to `"-keep"` keep the stored secret.
    pub fn mcp_upsert(
        &self,
        id: Option<String>,
        name: &str,
        config: &Value,
        enabled: bool,
        note: &str,
        actor: &str,
    ) -> Result<String> {
        let id = id.unwrap_or_else(|| new_id("mc"));
        let (stored_config, active_version) = {
            let conn = lock(&self.conn);
            let existing: Option<(String, i64)> = conn
                .query_row(
                    "SELECT config, active_version FROM mcp WHERE id=?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let merged = match existing.as_ref() {
                Some((old_json, _)) => merge_keep(config, &serde_json::from_str(old_json).unwrap_or(Value::Null)),
                None => config.clone(),
            };
            (merged, existing.map(|(_, v)| v).unwrap_or(0))
        };
        let mut conn = lock(&self.conn);
        let  tx = conn.transaction()?;
        let next_version = if active_version == 0 {
            1
        } else {
            let max: i64 = tx.query_row(
                "SELECT COALESCE(MAX(version),0) FROM mcp_versions WHERE mcp_id=?1",
                params![id],
                |r| r.get(0),
            )?;
            max + 1
        };
        let now = now_ms();
        tx.execute(
            "INSERT INTO mcp (id,name,config,enabled,active_version,updated_at,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(id) DO UPDATE SET
               name=excluded.name, config=excluded.config, enabled=excluded.enabled,
               active_version=excluded.active_version, updated_at=excluded.updated_at",
            params![
                id,
                name,
                serde_json::to_string(&stored_config)?,
                i64::from(enabled),
                next_version,
                now,
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO mcp_versions (mcp_id,version,note,created_at,created_by) VALUES (?1,?2,?3,?4,?5)",
            params![id, next_version, note, now, actor],
        )?;
        tx.execute(
            "INSERT INTO mcp_version_config (mcp_id,version,config) VALUES (?1,?2,?3)",
            params![id, next_version, serde_json::to_string(&stored_config)?],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn mcp_get(&self, id: &str) -> Result<Option<crate::protocol::McpEntry>> {
        Ok(self.mcp_list()?.into_iter().find(|m| m.id == id))
    }

    pub fn mcp_delete(&self, id: &str) -> Result<()> {
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM mcp WHERE id=?1", params![id])?;
        tx.execute("DELETE FROM mcp_versions WHERE mcp_id=?1", params![id])?;
        tx.execute("DELETE FROM mcp_version_config WHERE mcp_id=?1", params![id])?;
        tx.execute("DELETE FROM user_capability WHERE kind='mcp' AND cap_id=?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn mcp_versions(&self, id: &str) -> Result<Vec<CapabilityVersion>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT version,note,created_at,created_by FROM mcp_versions WHERE mcp_id=?1 ORDER BY version DESC",
        )?;
        let rows = stmt
            .query_map(params![id], |r| {
                Ok(CapabilityVersion {
                    version: r.get(0)?,
                    note: r.get(1)?,
                    created_at: r.get(2)?,
                    created_by: r.get(3)?,
                })
            })?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    pub fn mcp_version_config(&self, id: &str, version: i64) -> Result<Option<Value>> {
        let conn = lock(&self.conn);
        let raw: Option<String> = conn
            .query_row(
                "SELECT config FROM mcp_version_config WHERE mcp_id=?1 AND version=?2",
                params![id, version],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
    }

    /// Roll an MCP server's active config back to a historical version by
    /// creating a NEW version row pointing at the old content (history kept).
    /// Flip the enabled flag of one managed MCP server (benchmark variants
    /// switch capabilities off without touching their version history).
    pub fn set_mcp_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "UPDATE mcp SET enabled=?1, updated_at=?2 WHERE id=?3",
            params![i64::from(enabled), crate::protocol::now_ms(), id],
        )?;
        Ok(())
    }

    pub fn mcp_rollback(&self, id: &str, version: i64, actor: &str) -> Result<()> {
        let config = self
            .mcp_version_config(id, version)?
            .ok_or_else(|| anyhow::anyhow!("MCP 版本 {version} 不存在"))?;
        let name = self.mcp_get(id)?.map(|m| m.name).unwrap_or_default();
        self.mcp_upsert(Some(id.to_string()), &name, &config, true, &format!("回滚到 v{version}"), actor)?;
        Ok(())
    }

    // ---- managed Skills ----

    pub fn skills_list(&self) -> Result<Vec<crate::protocol::SkillEntry>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,name,path,description,enabled,active_version,updated_at FROM skills ORDER BY created_at",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(crate::protocol::SkillEntry {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    path: r.get(2)?,
                    description: r.get(3)?,
                    enabled: r.get::<_, i64>(4)? != 0,
                    active_version: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            })?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    /// Insert or update a managed skill, snapshotting the authoritative body.
    pub fn skill_upsert(
        &self,
        id: Option<String>,
        name: &str,
        path: &str,
        description: &str,
        body: &str,
        enabled: bool,
        note: &str,
        actor: &str,
    ) -> Result<String> {
        let id = id.unwrap_or_else(|| new_id("sk"));
        let existing_version: i64 = {
            let conn = lock(&self.conn);
            conn
                .query_row("SELECT active_version FROM skills WHERE id=?1", params![id], |r| r.get(0))
                .optional()?
                .unwrap_or(0)
        };
        let mut conn = lock(&self.conn);
        let  tx = conn.transaction()?;
        let next_version = if existing_version == 0 {
            1
        } else {
            let max: i64 = tx.query_row(
                "SELECT COALESCE(MAX(version),0) FROM skill_versions WHERE skill_id=?1",
                params![id],
                |r| r.get(0),
            )?;
            max + 1
        };
        let now = now_ms();
        tx.execute(
            "INSERT INTO skills (id,name,path,description,enabled,active_version,updated_at,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(id) DO UPDATE SET
               name=excluded.name, path=excluded.path, description=excluded.description,
               enabled=excluded.enabled, active_version=excluded.active_version,
               updated_at=excluded.updated_at",
            params![id, name, path, description, i64::from(enabled), next_version, now, now],
        )?;
        tx.execute(
            "INSERT INTO skill_versions (skill_id,version,note,created_at,created_by) VALUES (?1,?2,?3,?4,?5)",
            params![id, next_version, note, now, actor],
        )?;
        tx.execute(
            "INSERT INTO skill_version_body (skill_id,version,body) VALUES (?1,?2,?3)",
            params![id, next_version, body],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn skill_get(&self, id: &str) -> Result<Option<crate::protocol::SkillEntry>> {
        Ok(self.skills_list()?.into_iter().find(|s| s.id == id))
    }

    pub fn skill_delete(&self, id: &str) -> Result<()> {
        let mut conn = lock(&self.conn);
        let  tx = conn.transaction()?;
        tx.execute("DELETE FROM skills WHERE id=?1", params![id])?;
        tx.execute("DELETE FROM skill_versions WHERE skill_id=?1", params![id])?;
        tx.execute("DELETE FROM skill_version_body WHERE skill_id=?1", params![id])?;
        tx.execute("DELETE FROM user_capability WHERE kind='skill' AND cap_id=?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn skill_versions(&self, id: &str) -> Result<Vec<CapabilityVersion>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT version,note,created_at,created_by FROM skill_versions WHERE skill_id=?1 ORDER BY version DESC",
        )?;
        let rows = stmt
            .query_map(params![id], |r| {
                Ok(CapabilityVersion {
                    version: r.get(0)?,
                    note: r.get(1)?,
                    created_at: r.get(2)?,
                    created_by: r.get(3)?,
                })
            })?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    pub fn skill_version_body(&self, id: &str, version: i64) -> Result<Option<String>> {
        let conn = lock(&self.conn);
        Ok(conn
            .query_row(
                "SELECT body FROM skill_version_body WHERE skill_id=?1 AND version=?2",
                params![id, version],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Flip the enabled flag of one managed skill (see `set_mcp_enabled`).
    pub fn set_skill_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "UPDATE skills SET enabled=?1, updated_at=?2 WHERE id=?3",
            params![i64::from(enabled), crate::protocol::now_ms(), id],
        )?;
        Ok(())
    }

    pub fn skill_rollback(&self, id: &str, version: i64, actor: &str) -> Result<()> {
        let body = self
            .skill_version_body(id, version)?
            .ok_or_else(|| anyhow::anyhow!("技能版本 {version} 不存在"))?;
        let cur = self
            .skill_get(id)?
            .ok_or_else(|| anyhow::anyhow!("技能 {id} 不存在"))?;
        self.skill_upsert(Some(id.to_string()), &cur.name, &cur.path, &cur.description, &body, true, &format!("回滚到 v{version}"), actor)?;
        Ok(())
    }

    // ---- user grants (default deny for managed capabilities) ----

    pub fn grant_set(&self, username: &str, kind: &str, cap_id: &str, allowed: bool) -> Result<()> {
        let conn = lock(&self.conn);
        if allowed {
            conn.execute(
                "INSERT INTO user_capability (username,kind,cap_id,allowed) VALUES (?1,?2,?3,1)
                 ON CONFLICT(username,kind,cap_id) DO UPDATE SET allowed=1",
                params![username, kind, cap_id],
            )?;
        } else {
            conn.execute(
                "DELETE FROM user_capability WHERE username=?1 AND kind=?2 AND cap_id=?3",
                params![username, kind, cap_id],
            )?;
        }
        Ok(())
    }

    pub fn grants_for_user(&self, username: &str, kind: &str) -> Result<Vec<String>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT cap_id FROM user_capability WHERE username=?1 AND kind=?2 AND allowed=1",
        )?;
        let rows = stmt
            .query_map(params![username, kind], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    /// All grant rows, for the admin authorization matrix.
    pub fn grants_all(&self) -> Result<Vec<(String, String, String)>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT username,kind,cap_id FROM user_capability WHERE allowed=1",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    // ---- session ownership (which user may see which session) ----

    pub fn claim_session(&self, session_id: &str, owner: &str) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "INSERT INTO session_owner (session_id,owner,created_at) VALUES (?1,?2,?3)
             ON CONFLICT(session_id) DO UPDATE SET owner=excluded.owner",
            params![session_id, owner, now_ms()],
        )?;
        Ok(())
    }

    pub fn unclaim_session(&self, session_id: &str) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute("DELETE FROM session_owner WHERE session_id=?1", params![session_id])?;
        Ok(())
    }

    /// `None` = unowned (created before auth was enabled). Unowned sessions are
    /// visible to everyone only while auth is off; once on, only the owner
    /// sees a session (admin included).
    pub fn session_owner(&self, session_id: &str) -> Result<Option<String>> {
        let conn = lock(&self.conn);
        Ok(conn
            .query_row(
                "SELECT owner FROM session_owner WHERE session_id=?1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Master memory switch (default on).
    pub fn memory_enabled(&self) -> Result<bool> {
        let kv = self.config_map()?;
        Ok(memory_enabled_from_kv(&kv))
    }

    /// Save a global memory (scope forced to "global"). A record with no id
    /// gets a generated one; the stored record is returned for the caller.
    pub fn save_global_memory(&self, rec: &MemoryRecord) -> Result<MemoryRecord> {
        let mut rec = rec.clone();
        rec.scope = MEMORY_SCOPE_GLOBAL.to_string();
        if rec.id.trim().is_empty() {
            rec.id = new_id("mem");
        }
        if rec.created_at <= 0 {
            rec.created_at = now_ms();
        }
        let conn = lock(&self.conn);
        // Opportunistically drop already-expired rows before touching memory.
        let _ = memory_purge_expired_conn(&conn);
        memory_save_conn(&conn, &rec)?;
        Ok(rec)
    }

    /// Search global (scope="global") memories by keyword, unexpired only.
    pub fn search_global_memory(&self, query: &str, limit: usize) -> Result<Vec<MemoryRecord>> {
        let conn = lock(&self.conn);
        let _ = memory_purge_expired_conn(&conn);
        let mut found = memory_search_conn(&conn, query, limit)?;
        // The shared helper returns any scope; keep only global rows here.
        found.retain(|m| m.scope == MEMORY_SCOPE_GLOBAL);
        Ok(found)
    }

    /// Semantic search over global memories using the caller-supplied query
    /// vector (model id + dimension + values), with lexical fallback. Same
    /// scope filtering as `search_global_memory`.
    pub fn search_global_memory_with_vector(
        &self,
        query: &str,
        limit: usize,
        vector: Option<(&str, usize, &[f32])>,
    ) -> Result<Vec<MemoryRecord>> {
        let conn = lock(&self.conn);
        let _ = memory_purge_expired_conn(&conn);
        let mut found = memory_search_conn_with_vector(&conn, query, limit, vector)?;
        found.retain(|m| m.scope == MEMORY_SCOPE_GLOBAL);
        Ok(found)
    }

    /// List all unexpired global-scope memories (no keyword filter).
    pub fn list_global_memory(&self) -> Result<Vec<MemoryRecord>> {
        let conn = lock(&self.conn);
        let _ = memory_purge_expired_conn(&conn);
        memory_list_conn(&conn, Some(MEMORY_SCOPE_GLOBAL))
    }

    /// Delete a global memory by id.
    pub fn delete_global_memory(&self, id: &str) -> Result<bool> {
        let conn = lock(&self.conn);
        memory_delete_conn(&conn, id)
    }

    /// Physically delete every expired global-scope memory row. Returns the
    /// number of rows removed (0 when nothing was stale).
    pub fn purge_expired_global_memory(&self) -> Result<usize> {
        let conn = lock(&self.conn);
        memory_purge_expired_conn(&conn)
    }
}

// ---------------------------------------------------------------------------
// per-workspace database
// ---------------------------------------------------------------------------

const SCHEMA_WORKSPACE: &str = r#"
CREATE TABLE IF NOT EXISTS session (
  id            TEXT PRIMARY KEY,
  title         TEXT NOT NULL,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL,
  provider      TEXT NOT NULL,
  model         TEXT NOT NULL,
  workspace_id  TEXT NOT NULL,
  workspace     TEXT NOT NULL,
  status        TEXT NOT NULL DEFAULT 'idle'
);
CREATE TABLE IF NOT EXISTS events (
  session_id  TEXT NOT NULL,
  seq         INTEGER NOT NULL,
  ts          INTEGER NOT NULL,
  type        TEXT NOT NULL,
  payload     TEXT NOT NULL,
  PRIMARY KEY (session_id, seq)
);
CREATE TABLE IF NOT EXISTS messages (
  session_id  TEXT NOT NULL,
  idx         INTEGER NOT NULL,
  json        TEXT NOT NULL,
  PRIMARY KEY (session_id, idx)
);
CREATE TABLE IF NOT EXISTS memory (
  id          TEXT PRIMARY KEY,
  scope       TEXT NOT NULL DEFAULT 'workspace',
  kind        TEXT NOT NULL DEFAULT 'pitfall',
  title       TEXT NOT NULL,
  content     TEXT NOT NULL,
  keywords    TEXT NOT NULL DEFAULT '',
  session_id  TEXT NOT NULL DEFAULT '',
  created_at  INTEGER NOT NULL,
  expires_at  INTEGER,
  hits        INTEGER NOT NULL DEFAULT 0,
  embedding   BLOB,
  embedding_model TEXT NOT NULL DEFAULT '',
  embedding_dim   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_memory_scope ON memory(scope);
CREATE INDEX IF NOT EXISTS idx_memory_expires ON memory(expires_at);
-- Workspace-scoped capabilities (admin managed). Version tables mirror the
-- global config.sqlite registry: every upsert snapshots content and rollback
-- creates a new version pointing at the old content (history is never lost).
-- `config` reuses the single server object shape of `.agents/mcp.json`;
-- `body` holds the authoritative SKILL.md text so an imported skill keeps
-- working after the file is removed.
CREATE TABLE IF NOT EXISTS mcp (
  id             TEXT PRIMARY KEY,
  name           TEXT NOT NULL UNIQUE,
  config         TEXT NOT NULL,
  enabled        INTEGER NOT NULL DEFAULT 1,
  active_version INTEGER NOT NULL DEFAULT 1,
  source         TEXT NOT NULL DEFAULT 'manual',
  created_at     INTEGER NOT NULL,
  updated_at     INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS mcp_versions (
  mcp_id     TEXT NOT NULL,
  version    INTEGER NOT NULL,
  note       TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  created_by TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (mcp_id, version)
);
CREATE TABLE IF NOT EXISTS mcp_version_config (
  mcp_id  TEXT NOT NULL,
  version INTEGER NOT NULL,
  config  TEXT NOT NULL,
  PRIMARY KEY (mcp_id, version)
);
CREATE TABLE IF NOT EXISTS skills (
  id             TEXT PRIMARY KEY,
  name           TEXT NOT NULL UNIQUE,
  description    TEXT NOT NULL DEFAULT '',
  body           TEXT NOT NULL DEFAULT '',
  dir            TEXT NOT NULL DEFAULT '',
  enabled        INTEGER NOT NULL DEFAULT 1,
  active_version INTEGER NOT NULL DEFAULT 1,
  source         TEXT NOT NULL DEFAULT 'manual',
  created_at     INTEGER NOT NULL,
  updated_at     INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS skill_versions (
  skill_id   TEXT NOT NULL,
  version    INTEGER NOT NULL,
  note       TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  created_by TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (skill_id, version)
);
CREATE TABLE IF NOT EXISTS skill_version_body (
  skill_id TEXT NOT NULL,
  version  INTEGER NOT NULL,
  body     TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (skill_id, version)
);
-- Durable session handoffs. Written by the compaction fallback when even a
-- hard truncation cannot bring the transcript back under the window: the
-- essentials of the session are recorded here (in the workspace DB, not in a
-- loose file) so a fresh session can pick the work up without the old
-- transcript. `content` is the Markdown handoff document, `files` a JSON array
-- of touched paths, `consumed_at` is set when a session takes it over.
CREATE TABLE IF NOT EXISTS handoff (
  id            TEXT PRIMARY KEY,
  session_id    TEXT NOT NULL DEFAULT '',
  reason        TEXT NOT NULL DEFAULT '',
  content       TEXT NOT NULL,
  files         TEXT NOT NULL DEFAULT '',
  before_tokens INTEGER NOT NULL DEFAULT 0,
  created_at    INTEGER NOT NULL,
  consumed_at   INTEGER
);
CREATE INDEX IF NOT EXISTS idx_handoff_created ON handoff(created_at);
-- Unloaded tool results (L0 / CCR). A tool result at or above the unload
-- threshold is stored here once at arrival; the transcript keeps only a
-- pointer (ref, size, command/head preview) that `context_retrieve` resolves
-- back to this row. `file_path` is set instead of `body` for very large
-- payloads, so the DB never balloons. `position` keeps the original order so a
-- ref maps back to the same transcript index across every view rebuild.
CREATE TABLE IF NOT EXISTS message_blob (
  blob_ref     TEXT PRIMARY KEY,
  session_id   TEXT NOT NULL,
  tool_call_id TEXT NOT NULL,
  tool_name    TEXT NOT NULL,
  kind         TEXT NOT NULL DEFAULT '',
  tokens       INTEGER NOT NULL DEFAULT 0,
  body         TEXT,
  file_path    TEXT,
  position     INTEGER NOT NULL DEFAULT 0,
  created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_blob_session ON message_blob(session_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_blob_call ON message_blob(tool_call_id);
-- Fold blocks (tiered compaction). A block's `summary` replaces the covered
-- span of the raw transcript in the model view; `start_idx..end_idx` is the
-- covered range (end exclusive), `covers` a JSON array of covered block ids for
-- distilled blocks. Blocks are promoted young → old after
-- `survived >= promotion_threshold` view rebuilds; old blocks are merged into a
-- higher tier, never garbage-collected by age.
CREATE TABLE IF NOT EXISTS compaction_block (
  block_id      TEXT PRIMARY KEY,
  session_id    TEXT NOT NULL,
  tier          INTEGER NOT NULL DEFAULT 1,
  summary       TEXT NOT NULL,
  start_idx     INTEGER NOT NULL DEFAULT 0,
  end_idx       INTEGER NOT NULL DEFAULT 0,
  covers        TEXT NOT NULL DEFAULT '[]',
  before_tokens INTEGER NOT NULL DEFAULT 0,
  after_tokens  INTEGER NOT NULL DEFAULT 0,
  generation    TEXT NOT NULL DEFAULT 'young',
  survived      INTEGER NOT NULL DEFAULT 0,
  active        INTEGER NOT NULL DEFAULT 1,
  created_at    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_block_session ON compaction_block(session_id, active);
-- Cross-turn message refs (mNNNNN). Minted once per transcript index so a ref
-- cited in a summary keeps pointing at the same message after the view is
-- rebuilt; never reused, even after the message is folded away.
CREATE TABLE IF NOT EXISTS compaction_ref (
  session_id TEXT NOT NULL,
  idx        INTEGER NOT NULL,
  ref        TEXT NOT NULL,
  PRIMARY KEY (session_id, idx)
);
-- Benchmark evaluation module. Datasets hold cases (prompt + expectation +
-- judge mode); runs snapshot the model/role/capability configuration used and
-- one result row is written per executed case.
CREATE TABLE IF NOT EXISTS bench_dataset (
  id          TEXT PRIMARY KEY,
  name        TEXT NOT NULL,
  source_file TEXT NOT NULL DEFAULT '',
  created_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS bench_case (
  id         TEXT PRIMARY KEY,
  dataset_id TEXT NOT NULL,
  seq        INTEGER NOT NULL,
  name       TEXT NOT NULL,
  prompt     TEXT NOT NULL,
  expected   TEXT NOT NULL DEFAULT '',
  judge      TEXT NOT NULL DEFAULT 'manual',
  note       TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_bench_case_dataset ON bench_case(dataset_id, seq);
CREATE TABLE IF NOT EXISTS bench_run (
  id                TEXT PRIMARY KEY,
  name              TEXT NOT NULL,
  dataset_id        TEXT NOT NULL,
  dataset_name      TEXT NOT NULL DEFAULT '',
  status            TEXT NOT NULL DEFAULT 'running',
  config_json       TEXT NOT NULL DEFAULT '{}',
  capabilities_json TEXT NOT NULL DEFAULT '{}',
  -- Version pins applied for this run (skill/MCP id + version) and the restore
  -- points needed to undo them. Empty object = "whatever was active".
  variant_json      TEXT NOT NULL DEFAULT '{}',
  created_at        INTEGER NOT NULL,
  finished_at       INTEGER,
  total             INTEGER NOT NULL DEFAULT 0,
  done              INTEGER NOT NULL DEFAULT 0,
  passed            INTEGER NOT NULL DEFAULT 0,
  failed            INTEGER NOT NULL DEFAULT 0,
  error             TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS bench_result (
  id          TEXT NOT NULL,
  run_id      TEXT NOT NULL,
  case_id     TEXT NOT NULL,
  seq         INTEGER NOT NULL,
  session_id  TEXT NOT NULL DEFAULT '',
  answer      TEXT NOT NULL DEFAULT '',
  judge       TEXT NOT NULL,
  passed      INTEGER,
  detail      TEXT NOT NULL DEFAULT '',
  manual_note TEXT NOT NULL DEFAULT '',
  duration_ms INTEGER NOT NULL DEFAULT 0,
  -- Provider-reported usage summed over the case transcript. 0 when the
  -- endpoint sent no usage block; `usage_reported` distinguishes the two.
  input_tokens      INTEGER NOT NULL DEFAULT 0,
  output_tokens     INTEGER NOT NULL DEFAULT 0,
  cache_read_tokens INTEGER NOT NULL DEFAULT 0,
  total_tokens      INTEGER NOT NULL DEFAULT 0,
  turns             INTEGER NOT NULL DEFAULT 0,
  tool_calls        INTEGER NOT NULL DEFAULT 0,
  usage_reported    INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (run_id, case_id)
);
CREATE INDEX IF NOT EXISTS idx_bench_result_run ON bench_result(run_id, seq);
CREATE INDEX IF NOT EXISTS idx_bench_result_id ON bench_result(id);
"#;

/// One row of the workspace `handoff` table: the externally stored state a
/// One unloaded tool result (L0 / CCR). `body` holds the original text unless
/// the payload was large enough to be exported to `file_path`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MessageBlobRecord {
    pub blob_ref: String,
    pub session_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    /// Coarse content kind ("file read" / "shell output" / "search output").
    pub kind: String,
    pub tokens: u64,
    pub body: Option<String>,
    pub file_path: Option<String>,
    /// Transcript index the pointer occupies (stable across view rebuilds).
    pub position: usize,
    pub created_at: i64,
}

/// One fold block (tiered compaction). `start..end` is the covered range of
/// the raw transcript (end exclusive); `covers` lists covered block ids when
/// the block was produced by distillation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CompactionBlockRecord {
    pub block_id: String,
    pub session_id: String,
    pub tier: u8,
    pub summary: String,
    pub start: usize,
    pub end: usize,
    pub covers: Vec<String>,
    pub before_tokens: u64,
    pub after_tokens: u64,
    /// "young" until `survived >= compact_promotion_threshold`, then "old".
    pub generation: String,
    pub survived: u32,
    pub active: bool,
    pub created_at: i64,
}

/// session leaves behind when in-context compaction can no longer fit.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HandoffRecord {
    pub id: String,
    pub session_id: String,
    pub reason: String,
    pub content: String,
    /// JSON array of touched file paths (kept as text for easy inspection).
    pub files: String,
    pub before_tokens: i64,
    pub created_at: i64,
    pub consumed_at: Option<i64>,
}

// ---- benchmark evaluation records ----

/// One case parsed from an uploaded dataset, before it gets an id.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BenchCaseDraft {
    pub name: String,
    pub prompt: String,
    pub expected: String,
    /// contains | regex | exact | manual
    pub judge: String,
    pub note: String,
    pub seq: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BenchDataset {
    pub id: String,
    pub name: String,
    pub source_file: String,
    pub created_at: i64,
    pub case_count: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BenchCase {
    pub id: String,
    pub dataset_id: String,
    pub seq: i64,
    pub name: String,
    pub prompt: String,
    pub expected: String,
    pub judge: String,
    pub note: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BenchRunNew {
    pub name: String,
    pub dataset_id: String,
    pub dataset_name: String,
    pub config_json: String,
    pub capabilities_json: String,
    #[serde(default = "default_variant_json")]
    pub variant_json: String,
    pub total: i64,
}

fn default_variant_json() -> String {
    "{}".into()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BenchRun {
    pub id: String,
    pub name: String,
    pub dataset_id: String,
    pub dataset_name: String,
    pub status: String,
    pub config_json: String,
    pub capabilities_json: String,
    #[serde(default = "default_variant_json")]
    pub variant_json: String,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub total: i64,
    pub done: i64,
    pub passed: i64,
    pub failed: i64,
    pub error: String,
}

/// Token / turn statistics summed over the case's transcript. `reported` is
/// false when the provider never sent a usage block (figures are 0).
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct BenchUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub total_tokens: i64,
    pub turns: i64,
    pub tool_calls: i64,
    pub reported: bool,
}

pub fn collect_usage(messages: &[AgentMessage]) -> BenchUsage {
    let mut u = BenchUsage::default();
    for m in messages {
        if let AgentMessage::Assistant(a) = m {
            u.turns += 1;
            if a.usage.total_tokens > 0 {
                u.reported = true;
                u.input_tokens += a.usage.input;
                u.output_tokens += a.usage.output;
                u.cache_read_tokens += a.usage.cache_read;
                u.total_tokens += a.usage.total_tokens;
            }
            u.tool_calls += a.content.iter().filter(|c| matches!(c, rpi_ai::Content::ToolCall(_))).count() as i64;
        }
    }
    u
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BenchResultRow {
    pub id: String,
    pub run_id: String,
    pub case_id: String,
    pub seq: i64,
    pub session_id: String,
    pub answer: String,
    pub judge: String,
    pub passed: Option<i64>,
    pub detail: String,
    pub manual_note: String,
    pub duration_ms: i64,
    pub usage: BenchUsage,
}

fn bench_run_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BenchRun> {
    Ok(BenchRun {
        id: r.get(0)?,
        name: r.get(1)?,
        dataset_id: r.get(2)?,
        dataset_name: r.get(3)?,
        status: r.get(4)?,
        config_json: r.get(5)?,
        capabilities_json: r.get(6)?,
        variant_json: r.get(7)?,
        created_at: r.get(8)?,
        finished_at: r.get(9)?,
        total: r.get(10)?,
        done: r.get(11)?,
        passed: r.get(12)?,
        failed: r.get(13)?,
        error: r.get(14)?,
    })
}

#[derive(Clone)]
pub struct WorkspaceDb {
    conn: Arc<Mutex<Connection>>,
    /// The `.rcode` directory (holds the DB, event logs and exported blobs).
    root: PathBuf,
}

impl WorkspaceDb {
    pub fn open(ws: &WorkspaceConfig) -> Result<Self> {
        let root = PathBuf::from(&ws.path).join(".rcode");
        fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
        let db_path = root.join("workspace.sqlite");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("open {}", db_path.display()))?;
        conn.execute_batch(SCHEMA_WORKSPACE)?;
        conn.execute_batch(crate::storage::search::SCHEMA)?;
        crate::storage::search::ensure_index(&conn)?;
        ensure_workspace_capability_columns(&conn)?;
        ensure_memory_embedding_columns(&conn)?;
        ensure_bench_usage_columns(&conn)?;
        ensure_bench_run_columns(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            root,
        })
    }

    /// The workspace's `.rcode` directory: DB, event logs, exported blobs.
    pub fn data_root(&self) -> PathBuf {
        self.root.clone()
    }

    /// A detached handle with no backing database. Used only by silent
    /// `EventBus` instances that must not touch the store (memory-summary runs).
    pub fn inert() -> Self {
        // A private in-memory SQLite connection satisfies the type without any
        // filesystem or schema side effects. All reads/writes on it go nowhere.
        // The schema is created so read helpers return empty results instead
        // of "no such table" (still no filesystem side effects).
        let conn = Connection::open_in_memory().expect("open inert sqlite");
        let _ = conn.execute_batch(SCHEMA_WORKSPACE);
        let _ = conn.execute_batch(crate::storage::search::SCHEMA);
        let _ = crate::storage::search::ensure_index(&conn);
        Self {
            conn: Arc::new(Mutex::new(conn)),
            root: std::env::temp_dir().join("rcode-inert"),
        }
    }

    // ---- workspace-scoped capabilities (MCP / Skills) ----
    //
    // Versioned exactly like the global config.sqlite registry: every upsert
    // snapshots content, and rollback creates a NEW version pointing at the
    // old content so history is never lost. Unlike the global registry there
    // are no per-user grants: a workspace capability applies to every session
    // in that workspace, mirroring how `.agents` files behave.

    pub fn ws_mcp_list(&self) -> Result<Vec<crate::protocol::WorkspaceMcpEntry>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,name,config,enabled,active_version,source,updated_at
             FROM mcp ORDER BY created_at",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            })?
            .filter_map(Result::ok)
            .filter_map(|(id, name, cfg, enabled, ver, source, upd)| {
                let config: Value = serde_json::from_str(&cfg).ok()?;
                Some(crate::protocol::WorkspaceMcpEntry {
                    id,
                    name,
                    config,
                    enabled: enabled != 0,
                    active_version: ver,
                    source,
                    updated_at: upd,
                })
            })
            .collect();
        Ok(rows)
    }

    pub fn ws_mcp_get(&self, id: &str) -> Result<Option<crate::protocol::WorkspaceMcpEntry>> {
        Ok(self.ws_mcp_list()?.into_iter().find(|m| m.id == id))
    }

    /// Insert or update one workspace MCP server, snapshotting `config` as a
    /// new version. `env`/`headers` values equal to `"-keep"` keep the stored
    /// secret (same contract as the global registry). `source` is only used
    /// when creating a row; updates preserve the original source.
    pub fn ws_mcp_upsert(
        &self,
        id: Option<String>,
        name: &str,
        config: &Value,
        enabled: bool,
        source: &str,
        note: &str,
        actor: &str,
    ) -> Result<String> {
        let id = id.unwrap_or_else(|| new_id("wm"));
        let (active_version, stored_config) = {
            let conn = lock(&self.conn);
            let existing: Option<(i64, String)> = conn
                .query_row(
                    "SELECT active_version,config FROM mcp WHERE id=?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let merged = match existing.as_ref() {
                Some((_, old_json)) => merge_keep(config, &serde_json::from_str(old_json).unwrap_or(Value::Null)),
                None => config.clone(),
            };
            (existing.map(|(v, _)| v).unwrap_or(0), merged)
        };
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        let next_version = if active_version == 0 {
            1
        } else {
            tx.query_row(
                "SELECT COALESCE(MAX(version),0) FROM mcp_versions WHERE mcp_id=?1",
                params![id],
                |r| r.get::<_, i64>(0),
            )? + 1
        };
        let now = crate::protocol::now_ms();
        let config_json = serde_json::to_string(&stored_config)?;
        tx.execute(
            "INSERT INTO mcp (id,name,config,enabled,active_version,source,created_at,updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?7)
             ON CONFLICT(id) DO UPDATE SET
               name=excluded.name, config=excluded.config, enabled=excluded.enabled,
               active_version=excluded.active_version, updated_at=excluded.updated_at",
            params![id, name, config_json, i64::from(enabled), next_version, source, now],
        )?;
        tx.execute(
            "INSERT INTO mcp_versions (mcp_id,version,note,created_at,created_by) VALUES (?1,?2,?3,?4,?5)",
            params![id, next_version, note, now, actor],
        )?;
        tx.execute(
            "INSERT INTO mcp_version_config (mcp_id,version,config) VALUES (?1,?2,?3)",
            params![id, next_version, config_json],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// Flip only the runtime flag. Enabling/disabling is not a content change,
    /// so it must not create a version (versions track edits only).
    pub fn ws_mcp_set_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        let conn = lock(&self.conn);
        Ok(conn.execute(
            "UPDATE mcp SET enabled=?1, updated_at=?2 WHERE id=?3",
            params![i64::from(enabled), crate::protocol::now_ms(), id],
        )? > 0)
    }

    pub fn ws_mcp_delete(&self, id: &str) -> Result<bool> {
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        if tx.execute("DELETE FROM mcp WHERE id=?1", params![id])? == 0 {
            return Ok(false);
        }
        tx.execute("DELETE FROM mcp_versions WHERE mcp_id=?1", params![id])?;
        tx.execute("DELETE FROM mcp_version_config WHERE mcp_id=?1", params![id])?;
        tx.commit()?;
        Ok(true)
    }

    pub fn ws_mcp_versions(&self, id: &str) -> Result<Vec<CapabilityVersion>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT version,note,created_at,created_by FROM mcp_versions
             WHERE mcp_id=?1 ORDER BY version DESC",
        )?;
        Ok(stmt
            .query_map(params![id], |r| {
                Ok(CapabilityVersion {
                    version: r.get(0)?,
                    note: r.get(1)?,
                    created_at: r.get(2)?,
                    created_by: r.get(3)?,
                })
            })?
            .filter_map(Result::ok)
            .collect())
    }

    pub fn ws_mcp_version_config(&self, id: &str, version: i64) -> Result<Option<Value>> {
        let conn = lock(&self.conn);
        let raw: Option<String> = conn
            .query_row(
                "SELECT config FROM mcp_version_config WHERE mcp_id=?1 AND version=?2",
                params![id, version],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub fn ws_mcp_rollback(&self, id: &str, version: i64, actor: &str) -> Result<()> {
        let config = self
            .ws_mcp_version_config(id, version)?
            .ok_or_else(|| anyhow::anyhow!("工作区 MCP 版本 {version} 不存在"))?;
        let cur = self
            .ws_mcp_get(id)?
            .ok_or_else(|| anyhow::anyhow!("工作区 MCP {id} 不存在"))?;
        // Keep the current enabled flag: rolling back content must not silently
        // re-enable a server the admin disabled.
        self.ws_mcp_upsert(
            Some(id.to_string()),
            &cur.name,
            &config,
            cur.enabled,
            &cur.source,
            &format!("回滚到 v{version}"),
            actor,
        )?;
        Ok(())
    }

    pub fn ws_skill_list(&self) -> Result<Vec<crate::protocol::WorkspaceSkillEntry>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,name,description,body,dir,enabled,active_version,source,updated_at
             FROM skills ORDER BY created_at",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(crate::protocol::WorkspaceSkillEntry {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    description: r.get(2)?,
                    body: r.get(3)?,
                    dir: r.get(4)?,
                    enabled: r.get::<_, i64>(5)? != 0,
                    active_version: r.get(6)?,
                    source: r.get(7)?,
                    updated_at: r.get(8)?,
                })
            })?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    pub fn ws_skill_get(&self, id: &str) -> Result<Option<crate::protocol::WorkspaceSkillEntry>> {
        Ok(self.ws_skill_list()?.into_iter().find(|s| s.id == id))
    }

    /// Insert or update one workspace skill, snapshotting the SKILL.md body.
    pub fn ws_skill_upsert(
        &self,
        id: Option<String>,
        name: &str,
        description: &str,
        body: &str,
        dir: &str,
        enabled: bool,
        source: &str,
        note: &str,
        actor: &str,
    ) -> Result<String> {
        let id = id.unwrap_or_else(|| new_id("ws"));
        let active_version = {
            let conn = lock(&self.conn);
            conn.query_row(
                "SELECT active_version FROM skills WHERE id=?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0)
        };
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        let next_version = if active_version == 0 {
            1
        } else {
            tx.query_row(
                "SELECT COALESCE(MAX(version),0) FROM skill_versions WHERE skill_id=?1",
                params![id],
                |r| r.get::<_, i64>(0),
            )? + 1
        };
        let now = crate::protocol::now_ms();
        tx.execute(
            "INSERT INTO skills (id,name,description,body,dir,enabled,active_version,source,created_at,updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)
             ON CONFLICT(id) DO UPDATE SET
               name=excluded.name, description=excluded.description, body=excluded.body,
               dir=excluded.dir, enabled=excluded.enabled, active_version=excluded.active_version,
               updated_at=excluded.updated_at",
            params![id, name, description, body, dir, i64::from(enabled), next_version, source, now],
        )?;
        tx.execute(
            "INSERT INTO skill_versions (skill_id,version,note,created_at,created_by) VALUES (?1,?2,?3,?4,?5)",
            params![id, next_version, note, now, actor],
        )?;
        tx.execute(
            "INSERT INTO skill_version_body (skill_id,version,body) VALUES (?1,?2,?3)",
            params![id, next_version, body],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// Flip only the runtime flag; no new version for enable/disable.
    pub fn ws_skill_set_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        let conn = lock(&self.conn);
        Ok(conn.execute(
            "UPDATE skills SET enabled=?1, updated_at=?2 WHERE id=?3",
            params![i64::from(enabled), crate::protocol::now_ms(), id],
        )? > 0)
    }

    pub fn ws_skill_delete(&self, id: &str) -> Result<bool> {
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        if tx.execute("DELETE FROM skills WHERE id=?1", params![id])? == 0 {
            return Ok(false);
        }
        tx.execute("DELETE FROM skill_versions WHERE skill_id=?1", params![id])?;
        tx.execute("DELETE FROM skill_version_body WHERE skill_id=?1", params![id])?;
        tx.commit()?;
        Ok(true)
    }

    pub fn ws_skill_versions(&self, id: &str) -> Result<Vec<CapabilityVersion>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT version,note,created_at,created_by FROM skill_versions
             WHERE skill_id=?1 ORDER BY version DESC",
        )?;
        Ok(stmt
            .query_map(params![id], |r| {
                Ok(CapabilityVersion {
                    version: r.get(0)?,
                    note: r.get(1)?,
                    created_at: r.get(2)?,
                    created_by: r.get(3)?,
                })
            })?
            .filter_map(Result::ok)
            .collect())
    }

    pub fn ws_skill_version_body(&self, id: &str, version: i64) -> Result<Option<String>> {
        let conn = lock(&self.conn);
        Ok(conn
            .query_row(
                "SELECT body FROM skill_version_body WHERE skill_id=?1 AND version=?2",
                params![id, version],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn ws_skill_rollback(&self, id: &str, version: i64, actor: &str) -> Result<()> {
        let body = self
            .ws_skill_version_body(id, version)?
            .ok_or_else(|| anyhow::anyhow!("工作区技能版本 {version} 不存在"))?;
        let cur = self
            .ws_skill_get(id)?
            .ok_or_else(|| anyhow::anyhow!("工作区技能 {id} 不存在"))?;
        self.ws_skill_upsert(
            Some(id.to_string()),
            &cur.name,
            &cur.description,
            &body,
            &cur.dir,
            cur.enabled,
            &cur.source,
            &format!("回滚到 v{version}"),
            actor,
        )?;
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionMeta>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,title,created_at,provider,model,workspace_id,workspace
             FROM session ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SessionMeta {
                id: r.get(0)?,
                title: r.get(1)?,
                created_at: r.get(2)?,
                provider: r.get(3)?,
                model: r.get(4)?,
                workspace_id: r.get(5)?,
                workspace: r.get(6)?,
            })
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    pub fn save_meta(&self, meta: &SessionMeta) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "INSERT INTO session (id,title,created_at,updated_at,provider,model,workspace_id,workspace,status)
             VALUES (?1,?2,?3,?3,?4,?5,?6,?7,'idle')
             ON CONFLICT(id) DO UPDATE SET
               title=excluded.title, updated_at=excluded.updated_at,
               provider=excluded.provider, model=excluded.model,
               workspace_id=excluded.workspace_id, workspace=excluded.workspace",
            params![
                meta.id,
                meta.title,
                meta.created_at,
                meta.provider,
                meta.model,
                meta.workspace_id,
                meta.workspace
            ],
        )?;
        Ok(())
    }

    pub fn rename(&self, id: &str, title: &str) -> Result<()> {
        let conn = lock(&self.conn);
        let now = now_ms();
        conn.execute(
            "UPDATE session SET title=?2, updated_at=?3 WHERE id=?1",
            params![id, title, now],
        )?;
        // The title is a searchable field, so the index row follows the rename.
        crate::storage::search::sync_title(&conn, id, title, now)?;
        Ok(())
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        if id.trim().is_empty() {
            bail!("invalid session id");
        }
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM session WHERE id=?1", params![id])?;
        tx.execute("DELETE FROM events WHERE session_id=?1", params![id])?;
        tx.execute("DELETE FROM messages WHERE session_id=?1", params![id])?;
        tx.execute("DELETE FROM message_blob WHERE session_id=?1", params![id])?;
        tx.execute("DELETE FROM compaction_block WHERE session_id=?1", params![id])?;
                tx.execute("DELETE FROM compaction_ref WHERE session_id=?1", params![id])?;
        // The search index is a derivation of `events`: dropping its rows in the
        // same transaction keeps a deleted session's text searchable.
        crate::storage::search::forget(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    /// Fork a session in one transaction: copy the session row plus a prefix of
    /// its event log and message transcript into a brand-new id.
    ///
    /// `event_seq` is the inclusive last source seq to copy (`None` = all);
    /// `message_count` is how many leading messages to copy (`None` = all).
    /// Both are computed by the caller from the same `agent_end` boundary so
    /// replay and model context describe the same conversation. Event seqs are
    /// preserved verbatim — the child's EventBus resumes from `last_seq`.
    pub fn fork_session(
        &self,
        src_id: &str,
        new_meta: &SessionMeta,
        event_seq: Option<u64>,
        message_count: Option<usize>,
    ) -> Result<()> {
        if src_id.trim().is_empty() || new_meta.id.trim().is_empty() {
            bail!("invalid session id");
        }
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO session (id,title,created_at,updated_at,provider,model,workspace_id,workspace,status)
             VALUES (?1,?2,?3,?3,?4,?5,?6,?7,'idle')",
            params![
                new_meta.id, new_meta.title, new_meta.created_at,
                new_meta.provider, new_meta.model,
                new_meta.workspace_id, new_meta.workspace,
            ],
        )?;
        match event_seq {
            Some(seq) => {
                tx.execute(
                    "INSERT INTO events (session_id,seq,ts,type,payload)
                     SELECT ?2,seq,ts,type,payload FROM events
                     WHERE session_id=?1 AND seq<=?3 ORDER BY seq ASC",
                    params![src_id, new_meta.id, seq as i64],
                )?;
            }
            None => {
                tx.execute(
                    "INSERT INTO events (session_id,seq,ts,type,payload)
                     SELECT ?2,seq,ts,type,payload FROM events
                     WHERE session_id=?1 ORDER BY seq ASC",
                    params![src_id, new_meta.id],
                )?;
            }
        }
        match message_count {
            Some(n) => {
                tx.execute(
                    "INSERT INTO messages (session_id,idx,json)
                     SELECT ?2,idx,json FROM messages
                     WHERE session_id=?1 AND idx<?3 ORDER BY idx ASC",
                    params![src_id, new_meta.id, n as i64],
                )?;
            }
            None => {
                tx.execute(
                    "INSERT INTO messages (session_id,idx,json)
                     SELECT ?2,idx,json FROM messages
                     WHERE session_id=?1 ORDER BY idx ASC",
                    params![src_id, new_meta.id],
                )?;
            }
        }
        // Unloaded tool results and fold blocks belong to the copied prefix:
        // without them the child would show pointers it cannot resolve and
        // summaries whose source messages are gone.
        tx.execute(
            "INSERT OR REPLACE INTO message_blob
             (blob_ref,session_id,tool_call_id,tool_name,kind,tokens,body,file_path,position,created_at)
             SELECT blob_ref,?2,tool_call_id,tool_name,kind,tokens,body,file_path,position,created_at
             FROM message_blob WHERE session_id=?1",
            params![src_id, new_meta.id],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO compaction_block
             (block_id,session_id,tier,summary,start_idx,end_idx,covers,before_tokens,after_tokens,generation,survived,active,created_at)
             SELECT block_id,?2,tier,summary,start_idx,end_idx,covers,before_tokens,after_tokens,generation,survived,active,created_at
             FROM compaction_block WHERE session_id=?1",
            params![src_id, new_meta.id],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO compaction_ref (session_id,idx,ref)
             SELECT ?2,idx,ref FROM compaction_ref WHERE session_id=?1",
            params![src_id, new_meta.id],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ---- append-only event stream ----

    pub fn append_event(&self, id: &str, event: &WireEvent) -> Result<()> {
        let payload = serde_json::to_string(&event.payload)?;
        let conn = lock(&self.conn);
        conn.execute(
            "INSERT INTO events (session_id,seq,ts,type,payload) VALUES (?1,?2,?3,?4,?5)",
            params![id, event.seq as i64, event.ts, event.kind, payload],
        )?;
        Ok(())
    }

    pub fn read_events(&self, id: &str, since: u64) -> Result<Vec<WireEvent>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT seq,ts,type,payload FROM events
             WHERE session_id=?1 AND seq > ?2 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![id, since as i64], |r| {
            let raw: String = r.get(3)?;
            Ok(WireEvent {
                seq: r.get::<_, i64>(0)? as u64,
                ts: r.get(1)?,
                kind: r.get(2)?,
                payload: serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null),
            })
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    pub fn last_seq(&self, id: &str) -> Result<u64> {
        let conn = lock(&self.conn);
        let seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM events WHERE session_id=?1",
            params![id],
            |r| r.get(0),
        )?;
        Ok(seq.max(0) as u64)
    }

    // ---- full-text search (derived from `events`, see storage/search.rs) ----

    /// Catch the derived index up to the append-only event log, then search
    /// every session in this workspace. Best hit per session, ranked.
    pub fn search_sessions(
        &self,
        query: &str,
        filter: &crate::storage::search::Filter<'_>,
    ) -> Result<crate::storage::search::Answer> {
        let mut conn = lock(&self.conn);
        crate::storage::search::search(&mut conn, query, filter)
    }

    /// Catch the index up without answering (startup backfill).
    pub fn search_index_pending(&self, max_rows: usize) -> Result<crate::storage::search::Coverage> {
        let mut conn = lock(&self.conn);
        crate::storage::search::index_pending(&mut conn, max_rows)
    }

    /// Every ranked match of one session, for in-session jump navigation.
    pub fn search_session(
        &self,
        session_id: &str,
        query: &str,
        fields: Option<&[i64]>,
        limit: usize,
    ) -> Result<crate::storage::search::Answer> {
        let mut conn = lock(&self.conn);
        crate::storage::search::search_within(&mut conn, session_id, query, fields, limit)
    }

    // ---- rpi message transcript ----

    pub fn read_messages(&self, id: &str) -> Result<Vec<AgentMessage>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT json FROM messages WHERE session_id=?1 ORDER BY idx ASC",
        )?;
        let rows = stmt.query_map(params![id], |r| r.get::<_, String>(0))?;
        Ok(rows
            .filter_map(Result::ok)
            .filter_map(|raw| serde_json::from_str::<AgentMessage>(&raw).ok())
            .collect())
    }

    pub fn save_messages(&self, id: &str, messages: &[AgentMessage]) -> Result<()> {
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM messages WHERE session_id=?1", params![id])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO messages (session_id,idx,json) VALUES (?1,?2,?3)",
            )?;
            for (idx, message) in messages.iter().enumerate() {
                let json = serde_json::to_string(message)?;
                stmt.execute(params![id, idx as i64, json])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // ---- unloaded tool results (L0 / CCR) ----

    /// Store one tool result's original content. `position` is the transcript
    /// index the pointer occupies, so a ref keeps mapping to the same index
    /// across view rebuilds.
    pub fn save_blob(&self, blob: &MessageBlobRecord) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "INSERT OR REPLACE INTO message_blob
             (blob_ref,session_id,tool_call_id,tool_name,kind,tokens,body,file_path,position,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                blob.blob_ref,
                blob.session_id,
                blob.tool_call_id,
                blob.tool_name,
                blob.kind,
                blob.tokens as i64,
                blob.body,
                blob.file_path,
                blob.position as i64,
                blob.created_at,
            ],
        )?;
        Ok(())
    }

    fn map_blob(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageBlobRecord> {
        Ok(MessageBlobRecord {
            blob_ref: r.get(0)?,
            session_id: r.get(1)?,
            tool_call_id: r.get(2)?,
            tool_name: r.get(3)?,
            kind: r.get(4)?,
            tokens: r.get::<_, i64>(5)? as u64,
            body: r.get(6)?,
            file_path: r.get(7)?,
            position: r.get::<_, i64>(8)? as usize,
            created_at: r.get(9)?,
        })
    }

    pub fn blob_by_ref(&self, session_id: &str, blob_ref: &str) -> Result<Option<MessageBlobRecord>> {
        let conn = lock(&self.conn);
        let row = conn
            .query_row(
                &format!(
                    "SELECT blob_ref,session_id,tool_call_id,tool_name,kind,tokens,body,file_path,position,created_at FROM message_blob WHERE session_id=?1 AND blob_ref=?2"
                ),
                params![session_id, blob_ref],
                |r| Self::map_blob(r),
            )
            .optional()?;
        Ok(row)
    }

    pub fn blob_by_call(&self, tool_call_id: &str) -> Result<Option<MessageBlobRecord>> {
        let conn = lock(&self.conn);
        let row = conn
            .query_row(
                "SELECT blob_ref,session_id,tool_call_id,tool_name,kind,tokens,body,file_path,position,created_at FROM message_blob WHERE tool_call_id=?1",
                params![tool_call_id],
                |r| Self::map_blob(r),
            )
            .optional()?;
        Ok(row)
    }

    /// Every stored blob of a session, in transcript order.
    pub fn list_blobs(&self, session_id: &str) -> Result<Vec<MessageBlobRecord>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT blob_ref,session_id,tool_call_id,tool_name,kind,tokens,body,file_path,position,created_at FROM message_blob WHERE session_id=?1 ORDER BY position ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |r| Self::map_blob(r))?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    /// `(count, total tokens)` of unloaded results for the context panel.
    pub fn blob_stats(&self, session_id: &str) -> Result<(u64, u64)> {
        let conn = lock(&self.conn);
        let (count, tokens) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(tokens),0) FROM message_blob WHERE session_id=?1",
            params![session_id],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )?;
        Ok((count, tokens))
    }

    // ---- fold blocks (tiered compaction) ----

    pub fn upsert_block(&self, block: &CompactionBlockRecord) -> Result<()> {
        let covers = serde_json::to_string(&block.covers)?;
        let conn = lock(&self.conn);
        conn.execute(
            "INSERT OR REPLACE INTO compaction_block
             (block_id,session_id,tier,summary,start_idx,end_idx,covers,before_tokens,
              after_tokens,generation,survived,active,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                block.block_id,
                block.session_id,
                block.tier as i64,
                block.summary,
                block.start as i64,
                block.end as i64,
                covers,
                block.before_tokens as i64,
                block.after_tokens as i64,
                block.generation,
                block.survived as i64,
                if block.active { 1 } else { 0 },
                block.created_at,
            ],
        )?;
        Ok(())
    }

    /// Active blocks of a session, in transcript order.
    pub fn active_blocks(&self, session_id: &str) -> Result<Vec<CompactionBlockRecord>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT block_id,session_id,tier,summary,start_idx,end_idx,covers,before_tokens,
                    after_tokens,generation,survived,active,created_at
             FROM compaction_block WHERE session_id=?1 AND active=1 ORDER BY start_idx ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            let covers: String = r.get(6)?;
            Ok(CompactionBlockRecord {
                block_id: r.get(0)?,
                session_id: r.get(1)?,
                tier: r.get::<_, i64>(2)? as u8,
                summary: r.get(3)?,
                start: r.get::<_, i64>(4)? as usize,
                end: r.get::<_, i64>(5)? as usize,
                covers: serde_json::from_str(&covers).unwrap_or_default(),
                before_tokens: r.get::<_, i64>(7)? as u64,
                after_tokens: r.get::<_, i64>(8)? as u64,
                generation: r.get(9)?,
                survived: r.get::<_, i64>(10)? as u32,
                active: r.get::<_, i64>(11)? != 0,
                created_at: r.get(12)?,
            })
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    /// Count of active blocks per tier (for the panel and the distill gate).
    pub fn block_tier_counts(&self, session_id: &str) -> Result<[u64; 4]> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT tier, COUNT(*) FROM compaction_block WHERE session_id=?1 AND active=1
             GROUP BY tier",
        )?;
        let mut counts = [0u64; 4];
        let rows = stmt.query_map(params![session_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows.flatten() {
            let (tier, count) = row;
            if (1..=3).contains(&tier) {
                counts[tier as usize] = count as u64;
            }
        }
        Ok(counts)
    }

    pub fn set_block_active(&self, block_id: &str, active: bool) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "UPDATE compaction_block SET active=?2 WHERE block_id=?1",
            params![block_id, if active { 1 } else { 0 }],
        )?;
        Ok(())
    }

    /// Increment survival counts; promote to "old" once `threshold` is reached.
    /// No age-based deactivation: old blocks are merged, never dropped.
    pub fn advance_blocks(&self, session_id: &str, threshold: u32) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "UPDATE compaction_block
             SET survived = survived + 1,
                 generation = CASE WHEN survived + 1 >= ?2 THEN 'old' ELSE generation END
             WHERE session_id=?1 AND active=1",
            params![session_id, threshold as i64],
        )?;
        Ok(())
    }

    /// Next block id (`bN`), counting retired blocks too so an id is never
    /// reused.
    pub fn next_block_id(&self, session_id: &str) -> Result<String> {
        let conn = lock(&self.conn);
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM compaction_block WHERE session_id=?1",
            params![session_id],
            |r| r.get(0),
        )?;
        Ok(format!("b{}", n + 1))
    }


    // ---- cross-turn message refs ----

    pub fn save_ref(&self, session_id: &str, index: usize, reference: &str) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "INSERT OR IGNORE INTO compaction_ref (session_id,idx,ref) VALUES (?1,?2,?3)",
            params![session_id, index as i64, reference],
        )?;
        Ok(())
    }

    /// `(index, ref)` pairs of a session, in transcript order.
    pub fn list_refs(&self, session_id: &str) -> Result<Vec<(usize, String)>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT idx, ref FROM compaction_ref WHERE session_id=?1 ORDER BY idx ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            Ok((r.get::<_, i64>(0)? as usize, r.get::<_, String>(1)?))
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    // ---- session handoffs (compaction last-resort state externalisation) ----

    /// Persist one handoff document for `session_id` and return the stored row.
    pub fn save_handoff(
        &self,
        session_id: &str,
        reason: &str,
        content: &str,
        files: &[String],
        before_tokens: u64,
    ) -> Result<HandoffRecord> {
        let rec = HandoffRecord {
            id: new_id("ho"),
            session_id: session_id.to_string(),
            reason: reason.to_string(),
            content: content.to_string(),
            files: serde_json::to_string(files).unwrap_or_else(|_| "[]".into()),
            before_tokens: before_tokens as i64,
            created_at: now_ms(),
            consumed_at: None,
        };
        let conn = lock(&self.conn);
        conn.execute(
            "INSERT INTO handoff (id,session_id,reason,content,files,before_tokens,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                rec.id,
                rec.session_id,
                rec.reason,
                rec.content,
                rec.files,
                rec.before_tokens,
                rec.created_at
            ],
        )?;
        Ok(rec)
    }

    /// Most recent handoff in this workspace, consumed or not.
    pub fn latest_handoff(&self) -> Result<Option<HandoffRecord>> {
        Ok(self.list_handoffs(1)?.into_iter().next())
    }

    /// Newest-first handoff rows.
    pub fn list_handoffs(&self, limit: usize) -> Result<Vec<HandoffRecord>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,session_id,reason,content,files,before_tokens,created_at,consumed_at
             FROM handoff ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                Ok(HandoffRecord {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    reason: r.get(2)?,
                    content: r.get(3)?,
                    files: r.get(4)?,
                    before_tokens: r.get(5)?,
                    created_at: r.get(6)?,
                    consumed_at: r.get(7)?,
                })
            })?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    /// Mark a handoff as taken over by a new session. Returns false when the id
    /// is unknown.
    pub fn mark_handoff_consumed(&self, id: &str) -> Result<bool> {
        let conn = lock(&self.conn);
        let n = conn.execute(
            "UPDATE handoff SET consumed_at=?2 WHERE id=?1 AND consumed_at IS NULL",
            params![id, now_ms()],
        )?;
        Ok(n > 0)
    }

    /// Save a workspace memory (scope forced to "workspace"). A record with no
    /// id gets a generated one; the stored record is returned for the caller.
    pub fn save_workspace_memory(&self, rec: &MemoryRecord) -> Result<MemoryRecord> {
        let mut rec = rec.clone();
        rec.scope = MEMORY_SCOPE_WORKSPACE.to_string();
        if rec.id.trim().is_empty() {
            rec.id = new_id("mem");
        }
        if rec.created_at <= 0 {
            rec.created_at = now_ms();
        }
        let conn = lock(&self.conn);
        // Opportunistically drop already-expired rows before touching memory.
        let _ = memory_purge_expired_conn(&conn);
        memory_save_conn(&conn, &rec)?;
        Ok(rec)
    }

    /// Search workspace (scope="workspace") memories by keyword, unexpired only.
    pub fn search_workspace_memory(&self, query: &str, limit: usize) -> Result<Vec<MemoryRecord>> {
        let conn = lock(&self.conn);
        let _ = memory_purge_expired_conn(&conn);
        let mut found = memory_search_conn(&conn, query, limit)?;
        found.retain(|m| m.scope == MEMORY_SCOPE_WORKSPACE);
        Ok(found)
    }

    /// Semantic search over workspace memories using the caller-supplied query
    /// vector, with lexical fallback. Same scope filtering as above.
    pub fn search_workspace_memory_with_vector(
        &self,
        query: &str,
        limit: usize,
        vector: Option<(&str, usize, &[f32])>,
    ) -> Result<Vec<MemoryRecord>> {
        let conn = lock(&self.conn);
        let _ = memory_purge_expired_conn(&conn);
        let mut found = memory_search_conn_with_vector(&conn, query, limit, vector)?;
        found.retain(|m| m.scope == MEMORY_SCOPE_WORKSPACE);
        Ok(found)
    }

    /// List all unexpired workspace-scope memories (no keyword filter).
    pub fn list_workspace_memory(&self) -> Result<Vec<MemoryRecord>> {
        let conn = lock(&self.conn);
        let _ = memory_purge_expired_conn(&conn);
        memory_list_conn(&conn, Some(MEMORY_SCOPE_WORKSPACE))
    }

    /// Delete a workspace memory by id.
    pub fn delete_workspace_memory(&self, id: &str) -> Result<bool> {
        let conn = lock(&self.conn);
        memory_delete_conn(&conn, id)
    }

    /// Physically delete every expired workspace-scope memory row. Returns the
    /// number of rows removed (0 when nothing was stale).
    pub fn purge_expired_workspace_memory(&self) -> Result<usize> {
        let conn = lock(&self.conn);
        memory_purge_expired_conn(&conn)
    }

    // ---- benchmark evaluation ----

    pub fn bench_dataset_create(
        &self,
        name: &str,
        source_file: &str,
        cases: &[BenchCaseDraft],
    ) -> Result<String> {
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        let id = new_id("bd");
        let now = crate::protocol::now_ms();
        tx.execute(
            "INSERT INTO bench_dataset (id,name,source_file,created_at) VALUES (?1,?2,?3,?4)",
            params![id, name, source_file, now],
        )?;
        for c in cases {
            tx.execute(
                "INSERT INTO bench_case (id,dataset_id,seq,name,prompt,expected,judge,note)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![new_id("bc"), id, c.seq, c.name, c.prompt, c.expected, c.judge, c.note],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn bench_dataset_list(&self) -> Result<Vec<BenchDataset>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT d.id,d.name,d.source_file,d.created_at,
                    (SELECT COUNT(*) FROM bench_case c WHERE c.dataset_id=d.id)
             FROM bench_dataset d ORDER BY d.created_at DESC",
        )?;
        Ok(stmt
            .query_map([], |r| {
                Ok(BenchDataset {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    source_file: r.get(2)?,
                    created_at: r.get(3)?,
                    case_count: r.get(4)?,
                })
            })?
            .filter_map(Result::ok)
            .collect())
    }

    pub fn bench_dataset_cases(&self, dataset_id: &str) -> Result<Vec<BenchCase>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,dataset_id,seq,name,prompt,expected,judge,note
             FROM bench_case WHERE dataset_id=?1 ORDER BY seq",
        )?;
        Ok(stmt
            .query_map(params![dataset_id], |r| {
                Ok(BenchCase {
                    id: r.get(0)?,
                    dataset_id: r.get(1)?,
                    seq: r.get(2)?,
                    name: r.get(3)?,
                    prompt: r.get(4)?,
                    expected: r.get(5)?,
                    judge: r.get(6)?,
                    note: r.get(7)?,
                })
            })?
            .filter_map(Result::ok)
            .collect())
    }

    pub fn bench_dataset_delete(&self, id: &str) -> Result<bool> {
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        if tx.execute("DELETE FROM bench_dataset WHERE id=?1", params![id])? == 0 {
            return Ok(false);
        }
        tx.execute("DELETE FROM bench_case WHERE dataset_id=?1", params![id])?;
        // Runs keep their own copy of the case snapshot fields, so history
        // stays readable after the dataset is deleted.
        tx.commit()?;
        Ok(true)
    }

    pub fn bench_run_create(&self, run: &BenchRunNew) -> Result<String> {
        let conn = lock(&self.conn);
        let id = new_id("br");
        conn.execute(
            "INSERT INTO bench_run (id,name,dataset_id,dataset_name,status,config_json,
                                    capabilities_json,variant_json,created_at,total)
             VALUES (?1,?2,?3,?4,'running',?5,?6,?7,?8,?9)",
            params![
                id,
                run.name,
                run.dataset_id,
                run.dataset_name,
                run.config_json,
                run.capabilities_json,
                run.variant_json,
                crate::protocol::now_ms(),
                run.total
            ],
        )?;
        Ok(id)
    }

    pub fn bench_run_list(&self) -> Result<Vec<BenchRun>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,name,dataset_id,dataset_name,status,config_json,capabilities_json,
                    variant_json,created_at,finished_at,total,done,passed,failed,error
             FROM bench_run ORDER BY created_at DESC",
        )?;
        Ok(stmt.query_map([], bench_run_row)?.filter_map(Result::ok).collect())
    }

    pub fn bench_run_get(&self, id: &str) -> Result<Option<BenchRun>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,name,dataset_id,dataset_name,status,config_json,capabilities_json,
                    variant_json,created_at,finished_at,total,done,passed,failed,error
             FROM bench_run WHERE id=?1",
        )?;
        Ok(stmt.query_map(params![id], bench_run_row)?.filter_map(Result::ok).next())
    }

    /// Overwrite the capability snapshot of a run. Called once the run's
    /// version pins are applied, so the stored snapshot reflects what the
    /// sessions actually loaded (and what restoring has to undo).
    pub fn bench_run_set_capabilities(&self, id: &str, capabilities_json: &str) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "UPDATE bench_run SET capabilities_json=?1 WHERE id=?2",
            params![capabilities_json, id],
        )?;
        Ok(())
    }

    pub fn bench_run_update_status(&self, id: &str, status: &str, error: &str) -> Result<()> {
        let conn = lock(&self.conn);
        let finished = if status == "running" { None } else { Some(crate::protocol::now_ms()) };
        conn.execute(
            "UPDATE bench_run SET status=?1, error=?2, finished_at=?3 WHERE id=?4",
            params![status, error, finished, id],
        )?;
        Ok(())
    }

    pub fn bench_run_delete(&self, id: &str) -> Result<bool> {
        let mut conn = lock(&self.conn);
        let tx = conn.transaction()?;
        if tx.execute("DELETE FROM bench_run WHERE id=?1", params![id])? == 0 {
            return Ok(false);
        }
        tx.execute("DELETE FROM bench_result WHERE run_id=?1", params![id])?;
        tx.commit()?;
        Ok(true)
    }

    pub fn bench_result_upsert(&self, r: &BenchResultRow) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "INSERT INTO bench_result (id,run_id,case_id,seq,session_id,answer,judge,passed,
                                       detail,manual_note,duration_ms,
                                       input_tokens,output_tokens,cache_read_tokens,total_tokens,
                                       turns,tool_calls,usage_reported)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'',?10,?11,?12,?13,?14,?15,?16,?17)
             ON CONFLICT(run_id, case_id) DO UPDATE SET
               session_id=excluded.session_id, answer=excluded.answer, judge=excluded.judge,
               passed=excluded.passed, detail=excluded.detail, duration_ms=excluded.duration_ms,
               input_tokens=excluded.input_tokens, output_tokens=excluded.output_tokens,
               cache_read_tokens=excluded.cache_read_tokens, total_tokens=excluded.total_tokens,
               turns=excluded.turns, tool_calls=excluded.tool_calls,
               usage_reported=excluded.usage_reported",
            params![
                new_id("bres"),
                r.run_id,
                r.case_id,
                r.seq,
                r.session_id,
                r.answer,
                r.judge,
                r.passed,
                r.detail,
                r.duration_ms,
                r.usage.input_tokens,
                r.usage.output_tokens,
                r.usage.cache_read_tokens,
                r.usage.total_tokens,
                r.usage.turns,
                r.usage.tool_calls,
                i64::from(r.usage.reported),
            ],
        )?;
        Ok(())
    }

    /// Recompute the run counters from its result rows (called after each case
    /// so a crash mid-run still leaves consistent numbers).
    pub fn bench_run_refresh_counters(&self, run_id: &str) -> Result<()> {
        let conn = lock(&self.conn);
        conn.execute(
            "UPDATE bench_run SET
               done   = (SELECT COUNT(*) FROM bench_result WHERE run_id=?1),
               passed = (SELECT COUNT(*) FROM bench_result WHERE run_id=?1 AND passed=1),
               failed = (SELECT COUNT(*) FROM bench_result WHERE run_id=?1 AND passed=0)
             WHERE id=?1",
            params![run_id],
        )?;
        Ok(())
    }

    pub fn bench_result_set_manual(&self, result_id: &str, passed: bool, note: &str) -> Result<bool> {
        let conn = lock(&self.conn);
        Ok(conn.execute(
            "UPDATE bench_result SET passed=?1, manual_note=?2, judge='manual' WHERE id=?3",
            params![i64::from(passed), note, result_id],
        )? > 0)
    }

    pub fn bench_result_list(&self, run_id: &str) -> Result<Vec<BenchResultRow>> {
        let conn = lock(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id,run_id,case_id,seq,session_id,answer,judge,passed,detail,manual_note,duration_ms,
                    input_tokens,output_tokens,cache_read_tokens,total_tokens,turns,tool_calls,usage_reported
             FROM bench_result WHERE run_id=?1 ORDER BY seq",
        )?;
        Ok(stmt
            .query_map(params![run_id], |r| {
                Ok(BenchResultRow {
                    id: r.get(0)?,
                    run_id: r.get(1)?,
                    case_id: r.get(2)?,
                    seq: r.get(3)?,
                    session_id: r.get(4)?,
                    answer: r.get(5)?,
                    judge: r.get(6)?,
                    passed: r.get(7)?,
                    detail: r.get(8)?,
                    manual_note: r.get(9)?,
                    duration_ms: r.get(10)?,
                    usage: BenchUsage {
                        input_tokens: r.get(11)?,
                        output_tokens: r.get(12)?,
                        cache_read_tokens: r.get(13)?,
                        total_tokens: r.get(14)?,
                        turns: r.get(15)?,
                        tool_calls: r.get(16)?,
                        reported: r.get::<_, i64>(17)? != 0,
                    },
                })
            })?
            .filter_map(Result::ok)
            .collect())
    }
}


#[cfg(test)]
mod memory_tests {
    use super::*;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE memory (
                id TEXT PRIMARY KEY, scope TEXT NOT NULL DEFAULT 'workspace',
                kind TEXT NOT NULL DEFAULT 'pitfall', title TEXT NOT NULL,
                content TEXT NOT NULL, keywords TEXT NOT NULL DEFAULT '',
                session_id TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL,
                expires_at INTEGER, hits INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
        // Same in-place migration the real stores run, so the tests exercise
        // the actual row layout (embedding BLOB + model + dim).
        ensure_memory_embedding_columns(&conn).unwrap();
        conn
    }

    fn rec(id: &str, title: &str, kw: &str, expires: Option<i64>) -> MemoryRecord {
        MemoryRecord {
            id: id.into(),
            scope: "workspace".into(),
            kind: "pitfall".into(),
            title: title.into(),
            content: "不要依赖 Git Bash".into(),
            keywords: kw.into(),
            session_id: "s1".into(),
            created_at: 1000,
            expires_at: expires,
            hits: 0,
            embedding: None,
            embedding_model: String::new(),
            embedding_dim: 0,
        }
    }

    #[test]
    fn save_and_search_by_keyword() {
        let conn = test_conn();
        memory_save_conn(&conn, &rec("m1", "bash坑", "bash,windows", None)).unwrap();
        let found = memory_search_conn(&conn, "如何在bash里跑", 10).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "bash坑");
        // 不匹配的关键词
        assert!(memory_search_conn(&conn, "写rust", 10).unwrap().is_empty());
    }

    #[test]
    fn expired_memory_is_excluded() {
        let conn = test_conn();
        let now = now_ms();
        // 已过期
        memory_save_conn(&conn, &rec("old", "旧坑", "bash", Some(now - 1000))).unwrap();
        // 未过期
        memory_save_conn(&conn, &rec("new", "新坑", "bash", Some(now + 86400000))).unwrap();
        // 永不过期
        memory_save_conn(&conn, &rec("forever", "永久坑", "bash", None)).unwrap();
        let found = memory_search_conn(&conn, "bash", 10).unwrap();
        let titles: Vec<&str> = found.iter().map(|m| m.title.as_str()).collect();
        assert!(titles.contains(&"新坑"));
        assert!(titles.contains(&"永久坑"));
        assert!(!titles.contains(&"旧坑"));
    }

    #[test]
    fn delete_removes_row() {
        let conn = test_conn();
        memory_save_conn(&conn, &rec("m1", "坑", "bash", None)).unwrap();
        assert!(memory_delete_conn(&conn, "m1").unwrap());
        assert!(!memory_delete_conn(&conn, "m1").unwrap());
        assert!(memory_search_conn(&conn, "bash", 10).unwrap().is_empty());
    }

    #[test]
    fn empty_keyword_never_matches() {
        let conn = test_conn();
        memory_save_conn(&conn, &rec("m1", "无关键词", "", None)).unwrap();
        assert!(memory_search_conn(&conn, "bash", 10).unwrap().is_empty());
    }

    #[test]
    fn memory_switch_defaults_on() {
        // 缺省 = 开
        let kv: HashMap<String, String> = HashMap::new();
        assert!(memory_enabled_from_kv(&kv));
        // 显式关
        let mut kv = HashMap::new();
        kv.insert("memory_enabled".into(), "false".into());
        assert!(!memory_enabled_from_kv(&kv));
        // 显式开
        kv.insert("memory_enabled".into(), "true".into());
        assert!(memory_enabled_from_kv(&kv));
    }

    #[test]
    fn global_scope_is_forced() {
        // GlobalDb::save_global_memory 强制 scope=global；
        // 这里直接验证 memory_save_conn 不改 scope（scope 由调用方负责）。
        let conn = test_conn();
        let mut r = rec("m1", "全局坑", "bash", None);
        r.scope = "global".into();
        memory_save_conn(&conn, &r).unwrap();
        let found = memory_search_conn(&conn, "bash", 10).unwrap();
        assert_eq!(found[0].scope, "global");
    }

    #[test]
    fn purge_physically_removes_expired_rows() {
        let conn = test_conn();
        let now = now_ms();
        memory_save_conn(&conn, &rec("expired", "过期坑", "bash", Some(now - 1))).unwrap();
        memory_save_conn(&conn, &rec("alive", "有效坑", "bash", Some(now + 86400000))).unwrap();
        memory_save_conn(&conn, &rec("forever", "永久坑", "bash", None)).unwrap();

        // 过期行被物理删除，未过期/永久保留。
        let removed = memory_purge_expired_conn(&conn).unwrap();
        assert_eq!(removed, 1);
        let titles: Vec<String> = memory_list_conn(&conn, None)
            .unwrap()
            .into_iter()
            .map(|m| m.title)
            .collect();
        assert!(titles.contains(&"有效坑".to_string()));
        assert!(titles.contains(&"永久坑".to_string()));
        assert!(!titles.contains(&"过期坑".to_string()));
    }

    #[test]
    fn search_ranks_by_relevance() {
        let conn = test_conn();
        // 强相关：keyword "bash" 命中 prompt。
        memory_save_conn(&conn, &rec("strong", "bash坑", "bash", None)).unwrap();
        // 弱相关：keyword 不命中，但 title/body 含 prompt 词 "pip"。
        let mut weak = rec("weak", "pip 安装慢", "python", None);
        weak.content = "用 pip 下载包很慢".into();
        memory_save_conn(&conn, &weak).unwrap();
        // 无关：无任何重叠。
        memory_save_conn(&conn, &rec("none", "写rust", "rust", None)).unwrap();

        let found = memory_search_conn(&conn, "bash 和 pip 的坑", 10).unwrap();
        let titles: Vec<&str> = found.iter().map(|m| m.title.as_str()).collect();
        // 强相关排最前，弱相关次之，无关的不出现。
        assert_eq!(titles[0], "bash坑");
        assert!(titles.contains(&"pip 安装慢"));
        assert!(!titles.contains(&"写rust"));
    }

    // A stable fake embedding: three dims, each text maps to a fixed vector so
    // cosine similarity is deterministic across runs.
    fn fake_vec(a: f32, b: f32, c: f32) -> Vec<f32> {
        vec![a, b, c]
    }

    fn rec_with_vec(id: &str, title: &str, kw: &str, model: &str, dim: usize, v: Vec<f32>) -> MemoryRecord {
        let mut r = rec(id, title, kw, None);
        r.embedding = Some(v);
        r.embedding_model = model.into();
        r.embedding_dim = dim;
        r
    }

    #[test]
    fn embedding_blob_roundtrips() {
        let conn = test_conn();
        let v = fake_vec(0.1, -0.2, 0.3);
        memory_save_conn(&conn, &rec_with_vec("m1", "坑", "bash", "qwen3-vl-8b", 3, v.clone())).unwrap();
        let rows = memory_list_conn(&conn, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].embedding_model, "qwen3-vl-8b");
        assert_eq!(rows[0].embedding_dim, 3);
        let got = rows[0].embedding.as_ref().unwrap();
        for i in 0..3 {
            assert!((got[i] - v[i]).abs() < 1e-6);
        }
    }

    #[test]
    fn vector_search_ranks_semantically() {
        let conn = test_conn();
        // Query vector points at "bash" memory; "rust" memory is orthogonal.
        memory_save_conn(&conn, &rec_with_vec("bash", "bash坑", "bash", "m", 3, fake_vec(1.0, 0.0, 0.0))).unwrap();
        memory_save_conn(&conn, &rec_with_vec("rust", "rust记忆", "rust", "m", 3, fake_vec(0.0, 1.0, 0.0))).unwrap();

        let q = fake_vec(1.0, 0.0, 0.0);
        let found = memory_search_conn_with_vector(&conn, "任意", 10, Some(("m", 3, &q))).unwrap();
        let titles: Vec<&str> = found.iter().map(|m| m.title.as_str()).collect();
        assert_eq!(titles[0], "bash坑");
        assert!(!titles.contains(&"rust记忆"), "正交向量不应召回");
    }

    #[test]
    fn vector_from_other_model_is_ignored() {
        let conn = test_conn();
        // Same geometry but stored under a different model id -> never compared.
        memory_save_conn(&conn, &rec_with_vec("m1", "其他模型", "x", "model-b", 3, fake_vec(1.0, 0.0, 0.0))).unwrap();
        let q = fake_vec(1.0, 0.0, 0.0);
        // Semantic pass finds nothing comparable -> falls back to lexical;
        // "任意" shares no keyword so nothing is recalled.
        let found = memory_search_conn_with_vector(&conn, "完全无关词", 10, Some(("model-a", 3, &q))).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn vector_from_other_dimension_is_ignored() {
        let conn = test_conn();
        // Stored as dim-3, query is dim-2 -> not comparable, no mis-comparison.
        memory_save_conn(&conn, &rec_with_vec("m1", "三维记忆", "x", "m", 3, fake_vec(1.0, 0.0, 0.0))).unwrap();
        let q = vec![1.0, 0.0];
        let found = memory_search_conn_with_vector(&conn, "完全无关词", 10, Some(("m", 2, &q))).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn corrupt_blob_drops_vector() {
        let conn = test_conn();
        // Manually insert a blob whose length disagrees with embedding_dim.
        conn.execute(
            "INSERT INTO memory (id,scope,kind,title,content,keywords,session_id,created_at,expires_at,hits,embedding,embedding_model,embedding_dim)
             VALUES ('bad','workspace','pitfall','坏向量','c','bash','s',1000,NULL,0,X'0102','m',3)",
            [],
        ).unwrap();
        let rows = memory_list_conn(&conn, None).unwrap();
        assert!(rows[0].embedding.is_none(), "长度不符应丢弃向量");
    }

    #[test]
    fn lexical_fallback_when_no_vector_matches() {
        let conn = test_conn();
        // Memories have no vectors at all; keyword scorer must still work.
        memory_save_conn(&conn, &rec("m1", "bash坑", "bash,windows", None)).unwrap();
        let q = vec![0.0, 0.0, 0.0];
        let found = memory_search_conn_with_vector(&conn, "bash", 10, Some(("m", 3, &q))).unwrap();
        assert_eq!(found[0].title, "bash坑");
    }
}

#[cfg(test)]
mod handoff_tests {
    use super::*;

    fn db() -> WorkspaceDb {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_WORKSPACE).unwrap();
        WorkspaceDb {
            conn: Arc::new(Mutex::new(conn)),
            root: std::env::temp_dir().join("rcode-test-workspace"),
        }
    }

    #[test]
    fn handoff_save_list_and_consume() {
        let db = db();
        let rec = db
            .save_handoff(
                "s1",
                "transcript still above the window threshold after local compaction",
                "# Session handoff\n\nbody",
                &["src/a.rs".to_string(), "src/b.rs".to_string()],
                120_000,
            )
            .unwrap();
        assert!(rec.id.starts_with("ho-"));
        assert_eq!(rec.before_tokens, 120_000);
        assert_eq!(rec.consumed_at, None);

        let latest = db.latest_handoff().unwrap().expect("one row");
        assert_eq!(latest.id, rec.id);
        assert_eq!(latest.session_id, "s1");
        assert!(latest.content.contains("# Session handoff"));
        let files: Vec<String> = serde_json::from_str(&latest.files).unwrap();
        assert_eq!(files, vec!["src/a.rs".to_string(), "src/b.rs".to_string()]);

        assert!(db.mark_handoff_consumed(&rec.id).unwrap());
        // Second consume is a no-op (already consumed).
        assert!(!db.mark_handoff_consumed(&rec.id).unwrap());
        assert!(db.latest_handoff().unwrap().unwrap().consumed_at.is_some());
        assert!(!db.mark_handoff_consumed("ho-missing").unwrap());
    }
}

#[cfg(test)]
mod tiered_compaction_config_tests {
    use super::*;

    /// A fresh in-memory global config DB. `GlobalDb::open` always targets the
    /// real user config dir (it ignores its argument), so a test must never
    /// call it — that would read and rewrite the developer's own settings.
    fn db() -> GlobalDb {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_GLOBAL).unwrap();
        let db = GlobalDb {
            conn: Arc::new(Mutex::new(conn)),
            path: std::env::temp_dir().join("rcode-test-config.sqlite"),
        };
        db.seed(&std::env::temp_dir().join("rcode-test-ws")).unwrap();
        db
    }

    #[test]
    fn tiered_defaults_apply_when_keys_are_absent() {
        let db = db();
        let cfg = db.effective_config().unwrap();
        assert_eq!(cfg.compaction_mode, "mask_summary");


        assert!(cfg.ccr_enabled);
        assert_eq!(cfg.ccr_min_tool_tokens, 4_000);

        assert_eq!(cfg.compact_nudge_min_usage, 0.45);
        assert_eq!(cfg.compact_nudge_growth_tokens, 50_000);
        assert_eq!(cfg.compact_emergency_usage, 0.75);
        assert_eq!(cfg.compact_preserve_recent_messages, 3);
        assert_eq!(cfg.compact_promotion_threshold, 5);
        assert_eq!(cfg.compact_min_old_gen_blocks, 2);
    }

    #[test]
    fn tiered_keys_round_trip_and_unknown_modes_fall_back() {
        let db = db();
        db.set_config("compaction_mode", "tiered").unwrap();
        db.set_config("ccr_enabled", "false").unwrap();
        db.set_config("ccr_min_tool_tokens", "12000").unwrap();
        db.set_config("compact_nudge_growth_tokens", "30000").unwrap();
        db.set_config("compact_promotion_threshold", "7").unwrap();
        let kv = db.config_map().unwrap();
        let cfg = db.effective_config().unwrap();
        assert_eq!(cfg.compaction_mode, "tiered");
        assert!(!cfg.ccr_enabled);
        assert_eq!(cfg.ccr_min_tool_tokens, 12_000);
        assert_eq!(cfg.compact_nudge_growth_tokens, 30_000);
        assert_eq!(cfg.compact_promotion_threshold, 7);
        // A stale / hand-edited value must not switch the engine silently.
        db.set_config("compaction_mode", "typo").unwrap();
        assert_eq!(db.effective_config().unwrap().compaction_mode, "mask_summary");
    }
}

#[cfg(test)]
mod acp_config_tests {
    use super::*;
    use crate::protocol::{AcpAgentConfig, AcpConfig};

    fn db() -> GlobalDb {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_GLOBAL).unwrap();
        GlobalDb {
            conn: Arc::new(Mutex::new(conn)),
            path: std::env::temp_dir().join("rcode-test-acp-config.sqlite"),
        }
    }

    #[test]
    fn legacy_single_agent_config_migrates_to_one_profile() {
        let db = db();
        db.set_config("acp_enabled", "true").unwrap();
        db.set_config("acp_command", "claude-code-acp").unwrap();
        db.set_config("acp_args", r#"["--acp"]"#).unwrap();
        db.set_config("acp_timeout_secs", "600").unwrap();
        let cfg = db.effective_config().unwrap();
        assert!(cfg.acp_enabled);
        assert_eq!(cfg.acp_config.agents.len(), 1);
        let agent = cfg.acp_config.active().unwrap();
        assert_eq!(agent.command, "claude-code-acp");
        assert_eq!(agent.args, vec!["--acp"]);
        assert_eq!(agent.timeout_secs, 600);
        assert_eq!(cfg.acp_command, "claude-code-acp");
    }

    #[test]
    fn multi_agent_profiles_round_trip_and_active_switch_persists() {
        let db = db();
        let mut acp = AcpConfig {
            enabled: true,
            active_agent: "a1".into(),
            agents: vec![
                AcpAgentConfig {
                    id: "a1".into(),
                    name: "Claude".into(),
                    command: "claude-code-acp".into(),
                    model: "claude-sonnet-4-5".into(),
                    effort: "high".into(),
                    env: vec!["ANTHROPIC_MODEL={model}".into()],
                    ..Default::default()
                },
                AcpAgentConfig {
                    id: "a2".into(),
                    name: "Gemini".into(),
                    command: "npx @google/gemini-cli".into(),
                    args: vec!["--acp".into()],
                    ..Default::default()
                },
            ],
        };
        db.set_acp_config(&acp).unwrap();
        assert_eq!(db.settings_view().unwrap().acp_config, acp);
        assert_eq!(db.effective_config().unwrap().acp_command, "claude-code-acp");

        acp.active_agent = "a2".into();
        db.set_acp_config(&acp).unwrap();
        let view = db.settings_view().unwrap();
        assert_eq!(view.acp_config.active().unwrap().name, "Gemini");
        assert_eq!(view.acp_command, "npx @google/gemini-cli");

        // A stale active id falls back to the first profile.
        acp.active_agent = "missing".into();
        db.set_acp_config(&acp).unwrap();
        assert_eq!(db.settings_view().unwrap().acp_config.active_agent, "a1");
    }
}
