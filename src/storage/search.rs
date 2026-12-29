//! Session full-text search — the rcode port of dsh's `session-search-sqlite`
//! seam (`docs/subsystems/session-search.md` in deepseek-harness).
//!
//! The index is a **disposable derivation** of the append-only `events` table,
//! never a second source of truth:
//!
//!   * `search_doc`  — one row per searchable semantic field of one event
//!     (`owner` = session id, `seq` = event seq, `field` = [`FIELD_NAMES`] index),
//!   * `search_fts`  — contentless FTS5 **trigram** postings of the folded text,
//!     giving case-insensitive substring recall for terms of 3+ code points,
//!   * `search_cjk`  — contentless FTS5 **bigram** postings, which cover the
//!     one- and two-character CJK terms a trigram index cannot express,
//!   * `search_progress` — per-session watermark (`last_seq`), so the build is
//!     incremental and a search only indexes what it has not seen yet.
//!
//! What dsh needs `paths` / `titles` / `writers` / `stored_sessions` for — one
//! Session inheriting another's history, several processes sharing an index
//! file, a live tail ahead of persistence — rcode does not have: its sessions
//! are flat rows in the same database as their events. So the port drops those
//! four tables and keeps the parts that decide search quality: the two-tokenizer
//! split, the fold, exact verification, relevance scoring and excerpting, all of
//! which follow the harness implementation ([`match.ts`](text/match) semantics).
//!
//! FTS5 only proposes candidates; every hit is verified by an exact substring
//! check over the folded text, so a match is a real substring of what the user
//! saw, never an artefact of tokenisation. A term too short to have a gram
//! (1-2 code points, non-CJK) skips the index entirely and is verified by a
//! recency-bounded scan, which reports `complete: false` when the cap was hit.

use std::collections::HashMap;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

// ---------------------------------------------------------------------------
// schema + knobs
// ---------------------------------------------------------------------------

/// Searchable field ids. Index into [`FIELD_NAMES`]; `0` is metadata, not an
/// event, exactly as in dsh (a title has no event seq).
pub const F_TITLE: i64 = 0;
pub const F_PROMPT: i64 = 1;
pub const F_RESPONSE: i64 = 2;
pub const F_THINKING: i64 = 3;
pub const F_TOOL_CALL: i64 = 4;
pub const F_TOOL_RESULT: i64 = 5;

/// Stable names exposed to the API and the model tool (`fields` filter).
pub const FIELD_NAMES: [&str; 6] = [
    "title",
    "prompt",
    "response",
    "thinking",
    "tool_call",
    "tool_result",
];

/// Fields searched when the caller does not narrow them. Tool results stay out
/// by default (dsh's `defaultFields`): they are the bulk of the corpus and the
/// noisiest hits, so they are opt-in via `fields=tool_result`.
pub const DEFAULT_FIELDS: [i64; 5] = [F_TITLE, F_PROMPT, F_RESPONSE, F_THINKING, F_TOOL_CALL];

/// UTF-8 bytes of tool-result text kept per result (dsh's `maxToolResultBytes`).
const TOOL_RESULT_BYTES: usize = 4096;
/// Chars of a tool call's argument JSON kept per call.
const TOOL_CALL_CHARS: usize = 2000;
/// FTS5 postings one candidate walk reads at most.
const CANDIDATE_LIMIT: usize = 8000;
/// Code points of one excerpt (dsh's `excerptChars` is 200-ish).
const EXCERPT_CHARS: usize = 220;
/// Occurrences tracked per term for run / proximity analysis.
const TRACKED_OCCURRENCES: usize = 64;
/// Non-word code points allowed between two consecutive phrase terms.
const PHRASE_GAP: usize = 3;
/// Trigram terms one candidate expression uses at most.
const MAX_TRIGRAMS: usize = 24;

pub const DEFAULT_LIMIT: usize = 30;
pub const MAX_LIMIT: usize = 200;
/// Rows one catch-up pass indexes (a search calls it once, so a huge backlog
/// degrades to "answers from what it reached" instead of blocking).
pub const INDEX_BATCH_ROWS: usize = 4000;

/// Schema version of the derived index. Bump it whenever the extraction rules,
/// the tokenizers or the row shape change: an older index is reset in place and
/// rebuilt from `events`, never migrated (the rows are a derivation, dsh's
/// `SESSION_SEARCH_SQLITE_SCHEMA_VERSION` reasoning).
const INDEX_VERSION: i64 = 1;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS search_state (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  version   INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS search_doc (
  id     INTEGER PRIMARY KEY,        -- doubles as the FTS rowid
  owner  TEXT NOT NULL,              -- session id
  seq    INTEGER NOT NULL,
  time   INTEGER NOT NULL,           -- unix ms of the event (title: updated_at)
  field  INTEGER NOT NULL,
  text   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_search_doc_owner ON search_doc(owner, field);
CREATE INDEX IF NOT EXISTS idx_search_doc_time  ON search_doc(time DESC, id DESC);
CREATE TABLE IF NOT EXISTS search_progress (
  session_id TEXT PRIMARY KEY,
  last_seq   INTEGER NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS search_fts USING fts5(
  text,
  content = '',
  contentless_delete = 1,
  detail = 'none',
  tokenize = 'trigram case_sensitive 1'
);
CREATE VIRTUAL TABLE IF NOT EXISTS search_cjk USING fts5(
  grams,
  content = '',
  contentless_delete = 1,
  detail = 'none',
  tokenize = 'unicode61 remove_diacritics 0'
);
"#;

// ---------------------------------------------------------------------------
// text folding (dsh's text.ts)
// ---------------------------------------------------------------------------

/// Normalise for storage: drop NUL, collapse every whitespace run to one
/// space, trim. Done once at index time so the folded comparison never sees a
/// newline artefact from a transcript.
fn clean_text(text: &str) -> String {
    text.split_whitespace()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .replace('\0', " ")
}

/// Whether a code point belongs to a script written without word spaces, and
/// therefore needs the bigram index.
fn is_cjk(c: char) -> bool {
    matches!(u32::from(c),
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x20000..=0x2A6DF | 0x2A700..=0x2B73F
        | 0x2B740..=0x2B81F | 0x2B820..=0x2CEAF | 0xF900..=0xFAFF | 0x2F800..=0x2FA1F
        | 0x3040..=0x309F | 0x30A0..=0x30FF | 0x31F0..=0x31FF
        | 0xAC00..=0xD7AF | 0x1100..=0x11FF | 0x3130..=0x318F | 0xFF00..=0xFF60)
}

/// Folded text plus, for every folded code point, the index of the source code
/// point it came from. Folding is a pure function of one code point, so a
/// substring of the source always folds to a substring of `chars` and a match
/// can be mapped back for highlighting.
struct Folded {
    chars: Vec<char>,
    src: Vec<usize>,
}

impl Folded {
    /// Source char index where folded position `at` begins.
    fn start(&self, at: usize) -> usize {
        self.src[at]
    }
    /// Source char index just past folded position `at`.
    fn end(&self, at: usize) -> usize {
        self.src[at] + 1
    }
}

fn fold(text: &str) -> Folded {
    let mut chars = Vec::with_capacity(text.len());
    let mut src = Vec::with_capacity(text.len());
    for (index, c) in text.chars().enumerate() {
        // NFKC first (full-width → half-width, ligatures), then full lowercase.
        for f in c.nfkc().flat_map(|x| x.to_lowercase()) {
            chars.push(f);
            src.push(index);
        }
    }
    Folded { chars, src }
}

/// Space-separated CJK grams of a folded run: every adjacent pair plus the last
/// character alone, so every one- and two-character CJK substring is either a
/// token or a token prefix.
fn cjk_grams(chars: &[char]) -> String {
    let mut out = String::new();
    let mut run: Vec<char> = Vec::new();
    let flush = |run: &mut Vec<char>, out: &mut String| {
        if run.is_empty() {
            return;
        }
        for pair in run.windows(2) {
            out.push(pair[0]);
            out.push(pair[1]);
            out.push(' ');
        }
        out.push(run[run.len() - 1]);
        out.push(' ');
        run.clear();
    };
    for c in chars {
        if is_cjk(*c) {
            run.push(*c);
        } else {
            flush(&mut run, &mut out);
        }
    }
    flush(&mut run, &mut out);
    out.trim().to_string()
}

// ---------------------------------------------------------------------------
// query compilation (dsh's match.ts::compileQuery)
// ---------------------------------------------------------------------------

/// One query term, folded for substring comparison.
struct Term {
    folded: Vec<char>,
}

/// A compiled query: every term must occur in one stored text.
struct Compiled {
    terms: Vec<Term>,
    /// FTS5 expression ANDing trigrams of the terms of 3+ code points.
    trigrams: Option<String>,
    /// FTS5 expression over CJK grams, used when no term has a trigram.
    cjk: Option<String>,
}

fn compile_query(query: &str) -> Option<Compiled> {
    let mut terms: Vec<Term> = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut chars = query.trim().chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        let raw = if c == '"' {
            // A quoted span is one term and may contain spaces; an unclosed
            // quote runs to the end of the query.
            let mut buf = String::new();
            while let Some(next) = chars.next() {
                if next == '"' {
                    break;
                }
                buf.push(next);
            }
            buf
        } else {
            let mut buf = String::new();
            buf.push(c);
            while let Some(&next) = chars.peek() {
                if next.is_whitespace() || next == '"' {
                    break;
                }
                buf.push(next);
                chars.next();
            }
            buf
        };
        let folded = fold(raw.trim());
        if folded.chars.is_empty() {
            continue;
        }
        let key: String = folded.chars.iter().collect();
        if seen.insert(key, ()).is_some() {
            continue;
        }
        terms.push(Term {
            folded: folded.chars,
        });
    }
    if terms.is_empty() {
        return None;
    }
    let trigrams = trigram_expression(&terms);
    let cjk = trigrams.is_none().then(|| {
        terms.iter().all(|t| t.folded.iter().all(|c| is_cjk(*c))).then(|| {
            terms
                .iter()
                .map(|t| {
                    let text: String = t.folded.iter().collect();
                    if t.folded.len() == 1 {
                        format!("\"{text}\"*")
                    } else {
                        format!("\"{text}\"")
                    }
                })
                .collect::<Vec<_>>()
                .join(" AND ")
        })
    })
    .flatten();
    Some(Compiled {
        terms,
        trigrams,
        cjk,
    })
}

/// AND the trigrams of every term long enough to have one, spreading the budget
/// over the terms and sampling evenly so long terms still constrain both ends.
fn trigram_expression(terms: &[Term]) -> Option<String> {
    let per_term: Vec<Vec<String>> = terms
        .iter()
        .filter(|t| t.folded.len() >= 3)
        .map(|t| {
            let mut grams: Vec<String> = Vec::new();
            let mut seen: HashMap<String, ()> = HashMap::new();
            for window in t.folded.windows(3) {
                let gram: String = window.iter().collect();
                if seen.insert(gram.clone(), ()).is_none() {
                    grams.push(gram);
                }
            }
            grams
        })
        .collect();
    if per_term.is_empty() {
        return None;
    }
    let share = (MAX_TRIGRAMS / per_term.len()).max(1);
    let mut chosen: Vec<String> = Vec::new();
    let mut known: HashMap<String, ()> = HashMap::new();
    for grams in &per_term {
        let stride = (grams.len() / share).max(1) + 1;
        let mut at = 0;
        while at < grams.len() {
            if known.insert(grams[at].clone(), ()).is_none() {
                chosen.push(grams[at].clone());
            }
            at += stride;
        }
        let last = grams.last().expect("a term with 3+ code points has a trigram");
        if known.insert(last.clone(), ()).is_none() {
            chosen.push(last.clone());
        }
    }
    Some(
        chosen
            .iter()
            .map(|gram| format!("\"{}\"", gram.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND "),
    )
}

// ---------------------------------------------------------------------------
// exact verification, scoring, excerpts (dsh's match.ts)
// ---------------------------------------------------------------------------

/// Facts of one verified match in one stored text.
struct Analysis {
    hits: usize,
    /// The whole text is exactly the query.
    whole: bool,
    /// Per-term word-boundary class at its best occurrence: 2 both ends, 1 one, 0 none.
    words: Vec<u8>,
    /// Folded code points of the longest in-order run of consecutive terms.
    run: usize,
    /// Folded code points of the shortest stretch holding every term.
    span: usize,
    /// Folded code points of all terms together.
    query: usize,
    length: usize,
    /// Folded offset the excerpt should centre on.
    focus: usize,
}

fn is_word_char(c: char) -> bool {
    c.is_alphabetic() || c.is_numeric() || c == '_'
}

fn boundary_class(folded: &[char], at: usize, term: &[char]) -> u8 {
    let opens = at == 0 || !is_word_char(term[0]) || !is_word_char(folded[at - 1]);
    if !opens {
        return 0;
    }
    let end = at + term.len();
    let closes = end >= folded.len() || !is_word_char(term[term.len() - 1]) || !is_word_char(folded[end]);
    u8::from(opens) + u8::from(closes)
}

/// Every occurrence of `needle` in `hay`, capped at [`TRACKED_OCCURRENCES`].
fn find_all(hay: &[char], needle: &[char]) -> Option<Vec<usize>> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let mut found = Vec::new();
    let mut at = 0;
    while at + needle.len() <= hay.len() {
        if hay[at..at + needle.len()] == *needle {
            found.push(at);
            if found.len() >= TRACKED_OCCURRENCES {
                break;
            }
            at += needle.len();
        } else {
            at += 1;
        }
    }
    (!found.is_empty()).then_some(found)
}

/// Locate every term once, then derive word boundaries, the longest in-order
/// run of consecutive terms and the shortest stretch holding every term.
fn analyze(folded: &[char], terms: &[Term]) -> Option<Analysis> {
    let mut hits = 0usize;
    let mut words = Vec::with_capacity(terms.len());
    let mut positions: Vec<Vec<usize>> = Vec::with_capacity(terms.len());
    for term in terms {
        let found = find_all(folded, &term.folded)?;
        let best = found
            .iter()
            .map(|&at| boundary_class(folded, at, &term.folded))
            .max()
            .unwrap_or(0);
        hits += found.len();
        words.push(best);
        positions.push(found);
    }
    let lengths: Vec<usize> = terms.iter().map(|t| t.folded.len()).collect();
    let query: usize = lengths.iter().sum();
    let longest = longest_run(folded, terms, &positions);
    let (span, cover_at) = if terms.len() == 1 {
        (query, positions[0][0])
    } else if longest.terms == terms.len() {
        (longest.end - longest.at, longest.at)
    } else {
        shortest_cover(&positions, &lengths)
    };
    // The whole text *is* the query: every term in order, separated by one space.
    let mut expected: Vec<char> = Vec::with_capacity(query + terms.len());
    for (index, term) in terms.iter().enumerate() {
        if index > 0 {
            expected.push(' ');
        }
        expected.extend(term.folded.iter().copied());
    }
    Some(Analysis {
        hits,
        whole: folded == expected,
        words,
        run: longest.run.max(lengths.iter().copied().max().unwrap_or(0)),
        span,
        query,
        length: folded.len(),
        focus: if longest.terms >= 2 { longest.at } else { cover_at },
    })
}

struct Run {
    run: usize,
    terms: usize,
    at: usize,
    end: usize,
}

/// The longest chain of consecutive query terms, in query order, separated only
/// by short non-word gaps (so `context: ` counts as adjacent).
fn longest_run(folded: &[char], terms: &[Term], positions: &[Vec<usize>]) -> Run {
    let mut best = Run {
        run: 0,
        terms: 0,
        at: 0,
        end: 0,
    };
    for first in 0..terms.len().saturating_sub(1) {
        for &start in &positions[first] {
            let mut end = start + terms[first].folded.len();
            let mut count = 1usize;
            let mut units = terms[first].folded.len();
            for next in first + 1..terms.len() {
                match phrase_next(folded, end, &terms[next].folded) {
                    Some(at) => {
                        end = at + terms[next].folded.len();
                        count += 1;
                        units += terms[next].folded.len();
                    }
                    None => break,
                }
            }
            if count >= 2 && units > best.run {
                best = Run {
                    run: units,
                    terms: count,
                    at: start,
                    end,
                };
            }
            if best.terms == terms.len() {
                return best;
            }
        }
    }
    best
}

/// Where the next term may start after one ending at `end`, skipping at most
/// [`PHRASE_GAP`] non-word code points.
fn phrase_next(folded: &[char], end: usize, next: &[char]) -> Option<usize> {
    for gap in 0..=PHRASE_GAP {
        if gap > 0 {
            let prev = end + gap - 1;
            if prev >= folded.len() || is_word_char(folded[prev]) {
                return None;
            }
        }
        if folded.get(end + gap..end + gap + next.len()) == Some(next) {
            return Some(end + gap);
        }
    }
    None
}

/// The shortest stretch holding one tracked occurrence of every term, by one
/// sliding window over all occurrences in text order.
fn shortest_cover(positions: &[Vec<usize>], lengths: &[usize]) -> (usize, usize) {
    let mut all: Vec<(usize, usize)> = Vec::new();
    for (term, found) in positions.iter().enumerate() {
        for &at in found {
            all.push((at, term));
        }
    }
    all.sort_unstable();
    let mut in_window = vec![0usize; positions.len()];
    let mut covered = 0usize;
    let mut left = 0usize;
    let mut best = (usize::MAX, 0usize);
    for &(at, term) in &all {
        if in_window[term] == 0 {
            covered += 1;
        }
        in_window[term] += 1;
        while covered == positions.len() {
            let (first_at, first_term) = all[left];
            // The window ends at the later end of its first and last occurrence;
            // a longer term in between may end later.
            let end = (at + lengths[term]).max(first_at + lengths[first_term]);
            if end - first_at < best.0 {
                best = (end - first_at, first_at);
            }
            in_window[first_term] -= 1;
            if in_window[first_term] == 0 {
                covered -= 1;
            }
            left += 1;
        }
    }
    if best.0 == usize::MAX {
        (0, 0)
    } else {
        best
    }
}

/// Relevance of one verified match, before any field weight (dsh's matchScore):
/// terms together in query order first, then whole words, then proximity; more
/// occurrences raise it slowly, longer text lowers it.
fn match_score(a: &Analysis) -> f64 {
    let hits = 1.0 + (a.hits as f64).ln();
    let words = a.words.iter().map(|w| f64::from(*w)).sum::<f64>() / a.words.len() as f64;
    let phrase = if a.query == 0 {
        0.0
    } else {
        (a.run as f64 / a.query as f64).min(1.0)
    };
    let near = if a.span == 0 {
        1.0
    } else {
        (a.query as f64 / a.span as f64).min(1.0)
    };
    let cohesion = 1.0 + 2.0 * phrase * phrase + 0.5 * near;
    let exactness = if a.whole { 2.0 } else { 1.0 } * (1.0 + 1.5 * words);
    hits * exactness * cohesion
        / (1.0 + (a.length as f64 / 1000.0).ln_1p() * (1.0 - 0.5 * phrase))
}

/// One visible piece of an excerpt: matched pieces are highlighted. Returned as
/// pieces rather than UTF-16 offsets so the browser cannot misalign them on
/// astral code points.
#[derive(Debug, Clone, Serialize)]
pub struct Segment {
    pub text: String,
    pub hit: bool,
}

/// A bounded excerpt centred on the best stretch of a match, with every term
/// occurrence inside it flagged.
fn build_excerpt(source: &str, folded: &Folded, terms: &[Term], focus: usize) -> Vec<Segment> {
    let src_chars: Vec<char> = source.chars().collect();
    // Every term occurrence, mapped back to source code-point intervals.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        for at in find_all(&folded.chars, &term.folded).unwrap_or_default() {
            spans.push((folded.start(at), folded.end(at + term.folded.len() - 1)));
        }
    }
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let total = src_chars.len();
    if total == 0 {
        return Vec::new();
    }
    // Window: up to a quarter of the budget precedes the focus, so an earlier
    // stray occurrence cannot push the real match out of view.
    let focus_src = if folded.src.is_empty() {
        0
    } else {
        folded.src[focus.min(folded.src.len() - 1)]
    };
    let (from, to) = if total <= EXCERPT_CHARS {
        (0, total)
    } else {
        let mut from = focus_src.saturating_sub(EXCERPT_CHARS / 4);
        let mut to = (from + EXCERPT_CHARS).min(total);
        if to - from < EXCERPT_CHARS {
            from = total - EXCERPT_CHARS;
            to = total;
        }
        (from, to)
    };
    let prefix = from > 0;
    let suffix = to < total;
    let mut segments: Vec<Segment> = Vec::new();
    let push = |text: String, hit: bool, segments: &mut Vec<Segment>| match segments.last_mut() {
        Some(last) if last.hit == hit => last.text.push_str(&text),
        _ => segments.push(Segment { text, hit }),
    };
    if prefix {
        push("…".into(), false, &mut segments);
    }
    let mut at = from;
    for (start, end) in &merged {
        let start = (*start).clamp(from, to);
        let end = (*end).clamp(from, to);
        if end <= start {
            continue;
        }
        if start > at {
            push(src_chars[at..start].iter().collect(), false, &mut segments);
        }
        push(src_chars[start..end].iter().collect(), true, &mut segments);
        at = end;
    }
    if at < to {
        push(src_chars[at..to].iter().collect(), false, &mut segments);
    }
    if suffix {
        push("…".into(), false, &mut segments);
    }
    segments
}

// ---------------------------------------------------------------------------
// extraction: events -> searchable fields
// ---------------------------------------------------------------------------

/// One extracted field of one event.
struct Extracted {
    field: i64,
    text: String,
}

fn cap_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit / 3).collect();
    out.push_str("…[truncated]");
    out
}

fn cap_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push_str("…[truncated]");
    out
}

/// Concatenate the `text` blocks of a serialized tool result (`content` array).
fn result_text(result: &Value) -> String {
    let mut out = Vec::new();
    if let Some(blocks) = result.get("content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    out.push(text.to_string());
                }
            }
        }
    }
    out.join("\n")
}

/// Pull the searchable semantic fields out of one wire event. Unknown kinds and
/// events with no user-visible text contribute nothing.
fn extract(kind: &str, payload: &Value) -> Vec<Extracted> {
    let mut out: Vec<Extracted> = Vec::new();
    let add = |field: i64, text: String, out: &mut Vec<Extracted>| {
        let text = clean_text(&text);
        if !text.is_empty() {
            out.push(Extracted { field, text });
        }
    };
    match kind {
        "user_message" => add(
            F_PROMPT,
            payload.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
            &mut out,
        ),
        "message_end" => {
            if payload.get("kind").and_then(Value::as_str) != Some("assistant") {
                return out; // tool results are indexed from `tool_end` instead
            }
            add(
                F_RESPONSE,
                payload.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                &mut out,
            );
            // Thinking and tool calls only exist in the serialized message.
            let Some(blocks) = payload.get("json").and_then(|j| j.get("content")).and_then(Value::as_array) else {
                return out;
            };
            let mut thinking = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("thinking") => {
                        if let Some(text) = block.get("thinking").and_then(Value::as_str) {
                            thinking.push(text.to_string());
                        }
                    }
                    Some("toolCall") => {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                        let args = block.get("arguments").cloned().unwrap_or(Value::Null);
                        add(
                            F_TOOL_CALL,
                            format!("{name} {}", cap_chars(&args.to_string(), TOOL_CALL_CHARS)),
                            &mut out,
                        );
                    }
                    _ => {}
                }
            }
            add(F_THINKING, thinking.join("\n"), &mut out);
        }
        "tool_end" => add(
            F_TOOL_RESULT,
            cap_bytes(&result_text(&payload.get("result").cloned().unwrap_or(Value::Null)), TOOL_RESULT_BYTES),
            &mut out,
        ),
        _ => {}
    }
    out
}

// ---------------------------------------------------------------------------
// incremental build
// ---------------------------------------------------------------------------

/// How much of the corpus the index answered from.
#[derive(Debug, Clone, Copy, Serialize, Default)]
pub struct Coverage {
    /// Searchable field rows in the index.
    pub docs: usize,
    /// Whether every event row was indexed when this search answered.
    pub complete: bool,
}

fn insert_doc(
    conn: &Connection,
    owner: &str,
    seq: i64,
    time: i64,
    field: i64,
    text: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO search_doc (owner,seq,time,field,text) VALUES (?1,?2,?3,?4,?5)",
        params![owner, seq, time, field, text],
    )?;
    let id = conn.last_insert_rowid();
    // Postings hold the FOLDED text, not the original: the trigram tokenizer is
    // case-sensitive, so indexing raw bytes would never answer a lowercase query
    // for "Landlock". `search_doc.text` keeps the original for the excerpt.
    let folded = fold(text);
    let folded_text: String = folded.chars.iter().collect();
    conn.execute(
        "INSERT INTO search_fts (rowid,text) VALUES (?1,?2)",
        params![id, folded_text],
    )?;
    let grams = cjk_grams(&folded.chars);
    if !grams.is_empty() {
        conn.execute(
            "INSERT INTO search_cjk (rowid,grams) VALUES (?1,?2)",
            params![id, grams],
        )?;
    }
    Ok(())
}

fn delete_docs(conn: &Connection, ids: &[i64]) -> Result<()> {
    for id in ids {
        conn.execute("DELETE FROM search_fts WHERE rowid=?1", params![id])?;
        conn.execute("DELETE FROM search_cjk WHERE rowid=?1", params![id])?;
        conn.execute("DELETE FROM search_doc WHERE id=?1", params![id])?;
    }
    Ok(())
}

/// Keep one title row per session in step with `session.title`. Titles are
/// metadata (field [`F_TITLE`], seq 0), so they are rewritten rather than
/// appended — a rename must not leave the old name searchable.
pub fn sync_title(conn: &Connection, id: &str, title: &str, time: i64) -> Result<bool> {
    let existing: Option<(i64, String)> = conn
        .query_row(
            "SELECT id,text FROM search_doc WHERE owner=?1 AND field=0",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let text = clean_text(title);
    if text.is_empty() {
        return Ok(false);
    }
    match existing {
        Some((_, old)) if old == text => Ok(false),
        Some((doc_id, _)) => {
            delete_docs(conn, &[doc_id])?;
            insert_doc(conn, id, 0, time, F_TITLE, &text)?;
            Ok(true)
        }
        None => {
            insert_doc(conn, id, 0, time, F_TITLE, &text)?;
            Ok(true)
        }
    }
}

fn sync_titles(conn: &mut Connection) -> Result<usize> {
    let sessions: Vec<(String, String, i64)> = {
        let mut stmt = conn.prepare("SELECT id,title,updated_at FROM session")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.filter_map(Result::ok).collect()
    };
    let mut changed = 0;
    for (id, title, updated_at) in sessions {
        changed += usize::from(sync_title(conn, &id, &title, updated_at)?);
    }
    Ok(changed)
}

/// Index everything the watermark has not seen, up to `max_rows` event rows.
/// Safe to call before every search: a caught-up index reads one `MAX(seq)`
/// per session and returns.
pub fn index_pending(conn: &mut Connection, max_rows: usize) -> Result<Coverage> {
    let mut complete = true;
    let mut budget = max_rows;
    sync_titles(conn)?;
    let ids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM session ORDER BY created_at DESC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.filter_map(Result::ok).collect()
    };
    for (index, id) in ids.iter().enumerate() {
        if budget == 0 {
            complete = false;
            break;
        }
        let last: i64 = conn
            .query_row(
                "SELECT last_seq FROM search_progress WHERE session_id=?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let take = budget;
        let rows: Vec<(i64, i64, String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT seq,ts,type,payload FROM events WHERE session_id=?1 AND seq>?2 ORDER BY seq ASC LIMIT ?3",
            )?;
            let found = stmt.query_map(params![id, last, take as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            found.filter_map(Result::ok).collect()
        };
        if rows.is_empty() {
            continue;
        }
        let mut seen = last;
        {
            let tx = conn.transaction()?;
            for (seq, ts, kind, raw) in &rows {
                let payload: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
                for field in extract(kind, &payload) {
                    insert_doc(&tx, id, *seq, *ts, field.field, &field.text)?;
                }
                seen = *seq;
            }
            tx.execute(
                "INSERT INTO search_progress (session_id,last_seq) VALUES (?1,?2)
                 ON CONFLICT(session_id) DO UPDATE SET last_seq=excluded.last_seq",
                params![id, seen],
            )?;
            tx.commit()?;
        }
        budget = budget.saturating_sub(rows.len());
        if budget == 0 && index + 1 < ids.len() {
            complete = false;
        }
    }
    let docs: i64 = conn.query_row("SELECT COUNT(*) FROM search_doc", [], |r| r.get(0))?;
    Ok(Coverage {
        docs: docs.max(0) as usize,
        complete,
    })
}

/// Drop a session's index rows in the caller's transaction, so a deleted
/// session cannot leave searchable text behind (invariant 14).
pub fn forget(conn: &Connection, session_id: &str) -> Result<()> {
    let ids: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT id FROM search_doc WHERE owner=?1")?;
        let rows = stmt.query_map(params![session_id], |r| r.get(0))?;
        rows.filter_map(Result::ok).collect()
    };
    delete_docs(conn, &ids)?;
    conn.execute(
        "DELETE FROM search_progress WHERE session_id=?1",
        params![session_id],
    )?;
    Ok(())
}

/// Reset the whole index (schema bump or a corrupted watermark): drop the
/// postings first, then the rows they point at.
pub fn reset(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM search_fts", [])?;
    conn.execute("DELETE FROM search_cjk", [])?;
    conn.execute("DELETE FROM search_doc", [])?;
    conn.execute("DELETE FROM search_progress", [])?;
    Ok(())
}

/// Open-time guard, run after [`SCHEMA`] is applied. A derived index of another
/// version is reset in place and rebuilt lazily: nothing here migrates rows, and
/// no session data can be lost because `events` remains the source of truth.
pub fn ensure_index(conn: &Connection) -> Result<()> {
    let version: Option<i64> = conn
        .query_row("SELECT version FROM search_state WHERE singleton=1", [], |r| r.get(0))
        .optional()?;
    match version {
        Some(v) if v == INDEX_VERSION => Ok(()),
        Some(_) => {
            reset(conn)?;
            conn.execute(
                "INSERT INTO search_state (singleton,version) VALUES (1,?1)
                 ON CONFLICT(singleton) DO UPDATE SET version=excluded.version",
                params![INDEX_VERSION],
            )?;
            tracing::info!("search index: schema bumped, derived index reset");
            Ok(())
        }
        None => {
            conn.execute(
                "INSERT INTO search_state (singleton,version) VALUES (1,?1)",
                params![INDEX_VERSION],
            )?;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// query
// ---------------------------------------------------------------------------

/// One ranked hit.
#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub session_id: String,
    pub title: String,
    pub created_at: i64,
    /// Event seq the match came from (`0` for a title match) — the browser
    /// scrolls there.
    pub seq: i64,
    pub time: i64,
    pub field: &'static str,
    pub snippet: String,
    pub segments: Vec<Segment>,
    pub score: f64,
}

/// A whole search answer.
#[derive(Debug, Clone, Serialize)]
pub struct Answer {
    pub query: String,
    pub items: Vec<Hit>,
    pub docs: usize,
    /// Whether the index held the whole stored history when it answered.
    pub complete: bool,
}

/// Who may see a session, decided by the API layer (auth + workspace scope);
/// the index itself stays ownership-agnostic.
pub struct Filter<'a> {
    /// Only these session ids, or `None` for every session in this database.
    pub only: Option<&'a [String]>,
    /// Never these (the caller's own session, or another user's).
    pub exclude: &'a [String],
    /// Semantic fields to search; `None` = [`DEFAULT_FIELDS`].
    pub fields: Option<&'a [i64]>,
    pub limit: usize,
}

/// One candidate whose terms were verified against the folded stored text.
struct Verified {
    owner: String,
    seq: i64,
    time: i64,
    field: i64,
    score: f64,
    focus: usize,
    text: String,
}

/// Compile, propose candidates, verify every term exactly, and apply the
/// visibility filter. Both search scopes share this.
fn verify(
    conn: &mut Connection,
    query: &str,
    filter: &Filter<'_>,
) -> Result<(Option<Compiled>, Vec<Verified>, bool)> {
    let Some(compiled) = compile_query(query) else {
        return Ok((None, Vec::new(), false));
    };
    let fields: Vec<i64> = filter.fields.map_or_else(|| DEFAULT_FIELDS.to_vec(), |f| f.to_vec());
    let (ids, bounded_walk) = candidates(conn, &compiled, &fields)?;
    let mut out: Vec<Verified> = Vec::new();
    let mut stmt = conn.prepare("SELECT owner,seq,time,field,text FROM search_doc WHERE id=?1")?;
    for id in ids {
        let row = stmt
            .query_row(params![id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .optional()?;
        let Some((owner, seq, time, field, text)) = row else {
            continue;
        };
        if !fields.contains(&field) {
            continue;
        }
        if filter.exclude.iter().any(|id| *id == owner) {
            continue;
        }
        if let Some(only) = filter.only {
            if !only.iter().any(|id| *id == owner) {
                continue;
            }
        }
        let folded = fold(&text);
        let Some(analysis) = analyze(&folded.chars, &compiled.terms) else {
            continue;
        };
        out.push(Verified {
            owner,
            seq,
            time,
            field,
            score: match_score(&analysis),
            focus: analysis.focus,
            text,
        });
    }
    Ok((Some(compiled), out, bounded_walk))
}

/// Turn one verified candidate into a hit with its excerpt.
fn to_hit(conn: &Connection, compiled: &Compiled, v: Verified) -> Result<Hit> {
    let (title, created_at) = conn
        .query_row(
            "SELECT title,created_at FROM session WHERE id=?1",
            params![v.owner],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?
        .unwrap_or_else(|| (v.owner.clone(), v.time));
    let folded = fold(&v.text);
    let segments = build_excerpt(&v.text, &folded, &compiled.terms, v.focus);
    let snippet: String = segments.iter().map(|s| s.text.as_str()).collect();
    Ok(Hit {
        session_id: v.owner,
        title,
        created_at,
        seq: v.seq,
        time: v.time,
        field: FIELD_NAMES
            .get(v.field as usize)
            .copied()
            .unwrap_or("unknown"),
        snippet,
        segments,
        score: v.score,
    })
}

/// Cross-session search: one best-ranked hit per session, newest-strongest first.
pub fn search(conn: &mut Connection, query: &str, filter: &Filter<'_>) -> Result<Answer> {
    let coverage = index_pending(conn, INDEX_BATCH_ROWS)?;
    let (compiled, verified, bounded_walk) = verify(conn, query, filter)?;
    let Some(compiled) = compiled else {
        return Ok(Answer {
            query: query.to_string(),
            items: Vec::new(),
            docs: coverage.docs,
            complete: coverage.complete,
        });
    };
    // Keep the best field of each session; a content excerpt beats a title hit
    // at the same rank (dsh's `preferContentExcerpt`).
    let mut best: HashMap<String, Verified> = HashMap::new();
    for v in verified {
        let replace = match best.get(&v.owner) {
            Some(prev) => {
                v.score > prev.score
                    || (v.score == prev.score && prev.field == F_TITLE && v.field != F_TITLE)
            }
            None => true,
        };
        if replace {
            best.insert(v.owner.clone(), v);
        }
    }
    let mut hits = Vec::with_capacity(best.len());
    for v in best.into_values() {
        hits.push(to_hit(conn, &compiled, v)?);
    }
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.time.cmp(&a.time))
    });
    hits.truncate(filter.limit.max(1));
    Ok(Answer {
        query: query.to_string(),
        items: hits,
        docs: coverage.docs,
        complete: coverage.complete && !bounded_walk,
    })
}

/// Within-session search: every ranked match of one session, so the browser can
/// jump between them (dsh's `searchEvents`). `has_more` says the page was cut.
pub fn search_within(
    conn: &mut Connection,
    session_id: &str,
    query: &str,
    fields: Option<&[i64]>,
    limit: usize,
) -> Result<Answer> {
    let coverage = index_pending(conn, INDEX_BATCH_ROWS)?;
    let only = [session_id.to_string()];
    let filter = Filter {
        only: Some(&only),
        exclude: &[],
        fields,
        limit,
    };
    let (compiled, verified, bounded_walk) = verify(conn, query, &filter)?;
    let Some(compiled) = compiled else {
        return Ok(Answer {
            query: query.to_string(),
            items: Vec::new(),
            docs: coverage.docs,
            complete: coverage.complete,
        });
    };
    let mut verified = verified;
    verified.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.seq.cmp(&b.seq))
    });
    let had_more = verified.len() > limit.max(1);
    verified.truncate(limit.max(1));
    let mut hits = Vec::with_capacity(verified.len());
    for v in verified {
        hits.push(to_hit(conn, &compiled, v)?);
    }
    Ok(Answer {
        query: query.to_string(),
        items: hits,
        docs: coverage.docs,
        complete: coverage.complete && !bounded_walk && !had_more,
    })
}

/// FTS5 candidate rowids, newest first, plus whether the walk was a bounded
/// scan (short terms) or hit the candidate cap — both mean the answer may be
/// partial, which the caller reports as `complete: false`.
fn candidates(conn: &Connection, compiled: &Compiled, fields: &[i64]) -> Result<(Vec<i64>, bool)> {
    let mut ids: Vec<i64> = Vec::new();
    let mut scanned = false;
    if let Some(expr) = &compiled.trigrams {
        let mut stmt = conn.prepare(
            "SELECT rowid FROM search_fts WHERE search_fts MATCH ?1 ORDER BY rowid DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![expr, CANDIDATE_LIMIT as i64], |r| r.get::<_, i64>(0))?;
        ids.extend(rows.filter_map(Result::ok));
    } else if let Some(expr) = &compiled.cjk {
        let mut stmt = conn.prepare(
            "SELECT rowid FROM search_cjk WHERE search_cjk MATCH ?1 ORDER BY rowid DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![expr, CANDIDATE_LIMIT as i64], |r| r.get::<_, i64>(0))?;
        ids.extend(rows.filter_map(Result::ok));
    } else {
        // 1-2 code points with no CJK (such as `id` or `go`): no gram covers
        // them, so fall back to a recency-bounded scan and let the exact folded
        // verification decide each row (dsh's `recent.sql` path). Bounded by the
        // same candidate cap, so a huge corpus answers from its newest part and
        // reports `complete: false` rather than scanning everything.
        let placeholders: String = fields
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id FROM search_doc WHERE field IN ({placeholders}) \
             ORDER BY time DESC, id DESC LIMIT ?1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bound: Vec<i64> = Vec::with_capacity(fields.len() + 1);
        bound.push(CANDIDATE_LIMIT as i64);
        for field in fields {
            bound.push(*field);
        }
        let params: Vec<&dyn rusqlite::ToSql> = bound
            .iter()
            .map(|value| value as &dyn rusqlite::ToSql)
            .collect();
        let rows = stmt.query_map(params.as_slice(), |r| r.get::<_, i64>(0))?;
        ids.extend(rows.filter_map(Result::ok));
        scanned = true;
    }
    ids.sort_unstable();
    ids.dedup();
    let capped = ids.len() >= CANDIDATE_LIMIT;
    ids.truncate(CANDIDATE_LIMIT);
    // Walk newest first so a bounded answer still favours recent work.
    ids.reverse();
    Ok((ids, scanned || capped))
}

/// Map a `fields` request (names) onto ids. `None` when nothing valid was asked
/// for, so the caller falls back to [`DEFAULT_FIELDS`].
pub fn field_ids(names: &[String]) -> Option<Vec<i64>> {
    let out: Vec<i64> = names
        .iter()
        .filter_map(|name| {
            FIELD_NAMES
                .iter()
                .position(|field| *field == name.trim())
                .map(|id| id as i64)
        })
        .collect();
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn index() -> Connection {
        let conn = Connection::open_in_memory().expect("open memory sqlite");
        conn.execute_batch(SCHEMA).expect("schema");
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, title TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE events (session_id TEXT NOT NULL, seq INTEGER NOT NULL, ts INTEGER NOT NULL, type TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY (session_id, seq));",
        )
        .expect("fixtures");
        ensure_index(&conn).expect("ensure");
        conn
    }

    fn seed(conn: &Connection, session: &str, title: &str, events: &[(&str, &str)]) {
        conn.execute(
            "INSERT INTO session (id,title,created_at,updated_at) VALUES (?1,?2,1,2)",
            params![session, title],
        )
        .expect("session");
        for (seq, (kind, payload)) in events.iter().enumerate() {
            conn.execute(
                "INSERT INTO events (session_id,seq,ts,type,payload) VALUES (?1,?2,?3,?4,?5)",
                params![session, seq as i64 + 1, 1_700_000_000_000i64 + seq as i64, kind, payload],
            )
            .expect("event");
        }
    }

    #[test]
    fn fold_maps_cjk_and_ascii_case() {
        let folded = fold("Landlock 中文ＡＢＣ");
        let text: String = folded.chars.iter().collect();
        assert_eq!(text, "landlock 中文abc");
        // Full-width Ａ folds to `a` at folded index 10, which still maps back to
        // source code point 10, so a highlight lands on the right character.
        assert_eq!(folded.src[10], 10);
        assert_eq!(folded.end(10), 11);
    }

    #[test]
    fn cjk_grams_cover_one_and_two_character_terms() {
        assert_eq!(cjk_grams(&fold("会话全文搜索").chars), "会话 话全 全文 文搜 搜索 索");
        assert!(cjk_grams(&fold("hello 世界").chars).contains("世界"));
        assert_eq!(cjk_grams(&fold("plain english").chars), "");
    }

    #[test]
    fn excerpt_highlights_the_matched_span() {
        let text = "先说无关内容，然后再谈 landlock 的 confine 细节，结尾也无关。";
        let folded = fold(text);
        let compiled = compile_query("landlock").expect("compiled");
        let analysis = analyze(&folded.chars, &compiled.terms).expect("match");
        let segments = build_excerpt(text, &folded, &compiled.terms, analysis.focus);
        let joined: String = segments.iter().map(|s| s.text.as_str()).collect();
        assert!(joined.contains("landlock"));
        assert!(segments.iter().any(|s| s.hit && s.text == "landlock"));
    }

    #[test]
    fn search_finds_a_prompt_and_a_title_across_sessions() {
        let mut conn = index();
        seed(&conn, "s1", "Windows 沙箱踩坑", &[(
            "user_message",
            "{\"text\":\"为什么 Landlock 在 Windows 上不生效？\"}",
        )]);
        seed(&conn, "s2", "无关会话", &[(
            "message_end",
            "{\"kind\":\"assistant\",\"text\":\"答案在这里：landlock 只作用于 Linux 子进程。\",\"json\":{}}",
        )]);
        let filter = Filter {
            only: None,
            exclude: &[],
            fields: None,
            limit: 10,
        };
        let answer = search(&mut conn, "landlock", &filter).expect("search");
        assert_eq!(answer.items.len(), 2);
        assert!(answer.complete);
        let ids: Vec<&str> = answer.items.iter().map(|h| h.session_id.as_str()).collect();
        assert!(ids.contains(&"s1") && ids.contains(&"s2"));

        // A two-character CJK term has no trigram: the bigram index answers it.
        let cjk = search(&mut conn, "沙箱", &filter).expect("cjk search");
        assert_eq!(cjk.items.len(), 1);
        assert_eq!(cjk.items[0].session_id, "s1");
        assert_eq!(cjk.items[0].field, "title");

        // Every term must occur in one field.
        let both = search(&mut conn, "landlock windows", &filter).expect("both");
        assert_eq!(both.items.len(), 1);
        assert_eq!(both.items[0].session_id, "s1");
    }

    #[test]
    fn tool_result_is_opt_in_and_within_session_search_pages_matches() {
        let mut conn = index();
        seed(&conn, "s1", "工具输出", &[(
            "tool_end",
            "{\"id\":\"t1\",\"name\":\"shell\",\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"panic: codegen-units\"}]},\"is_error\":true}",
        ), (
            "message_end",
            "{\"kind\":\"assistant\",\"text\":\"codegen-units 调到 1 就好了\",\"json\":{}}",
        )]);
        let mut within = |fields: Option<&[i64]>| {
            search_within(&mut conn, "s1", "codegen", fields, 10).expect("within")
        };
        assert_eq!(within(None).items.len(), 1, "tool_result stays out by default");
        assert_eq!(
            within(Some(&[F_PROMPT, F_RESPONSE, F_TOOL_RESULT])).items.len(),
            2
        );
        assert_eq!(within(None).items[0].field, "response");
    }

    #[test]
    fn rename_replaces_the_title_row_and_delete_forgets_the_session() {
        let mut conn = index();
        seed(&conn, "s1", "旧标题甲鱼", &[]);
        seed(&conn, "s2", "别的", &[]);
        assert_eq!(
            search(&mut conn, "甲鱼", &Filter { only: None, exclude: &[], fields: None, limit: 5 })
                .expect("search")
                .items
                .len(),
            1
        );
        conn.execute("UPDATE session SET title='新标题鲸鱼', updated_at=3 WHERE id='s1'", [])
            .expect("rename");
        let after = search(&mut conn, "甲鱼", &Filter { only: None, exclude: &[], fields: None, limit: 5 })
            .expect("search");
        assert!(after.items.is_empty(), "the old title must stop matching");
        assert!(!search(&mut conn, "鲸鱼", &Filter { only: None, exclude: &[], fields: None, limit: 5 })
            .expect("search")
            .items
            .is_empty());
        // Mirrors `WorkspaceDb::delete_session`: the session row goes first in
        // the same transaction, then the derived rows, so title sync cannot
        // re-add what was just forgotten.
        conn.execute("DELETE FROM session WHERE id='s1'", []).expect("drop row");
        forget(&conn, "s1").expect("forget");
        assert_eq!(
            search(&mut conn, "鲸鱼", &Filter { only: None, exclude: &[], fields: None, limit: 5 })
                .expect("search")
                .items
                .len(),
            0
        );
    }
}
