'use strict';

/* core — global state, DOM/fetch helpers, event kinds, formatting utils.
   Loaded first: every other file reads `S` and the helpers declared here. */

const $ = (sel) => document.querySelector(sel);
const $$ = (sel) => Array.from(document.querySelectorAll(sel));

const EVENT_KINDS = [
  'session_created', 'user_message', 'status', 'agent_start', 'turn_start', 'turn_end',
  'message_start', 'message_delta', 'thinking_delta', 'message_end',
  'tool_start', 'tool_update', 'tool_end',
  'approval_request', 'approval_resolved', 'diff', 'agent_end', 'error', 'cancelled',
  'agents_loaded', 'replay_end', 'compaction', 'forked',
  'todo_update', 'question_request', 'question_resolved',
  // Memory lifecycle: save / recall / delete are surfaced as timeline rows.
  // They must be listed here or the SSE subscription never forwards them to
  // applyEvent(), leaving the timeline silent even though the backend logged
  // the event to the `events` table.
  'memory_saved', 'memory_recalled', 'memory_deleted',
  // Sub-agent delegation: the parent transcript shows a summary card for the
  // child session. Both kinds must be listed here or the SSE subscription
  // never forwards them.
  'subagent_started', 'subagent_finished',
  // ACP takeover: an external agent works on this session. Its process lands
  // in the same event stream, so the timeline shows it next to the built-in
  // agent's steps. `acp_prompt` is the handed-over task, `acp_message` /
  // `acp_thought` the agent's output, `acp_tool_*` its tool calls, and
  // `acp_started` / `acp_finished` / `acp_failed` the boundaries.
  'acp_started', 'acp_prompt', 'acp_message', 'acp_thought',
  'acp_tool_start', 'acp_tool_update', 'acp_usage', 'acp_plan', 'acp_mode',
  'acp_finished', 'acp_failed',
];

const EMPTY_HTML = `
  <div class="empty-state" id="empty-state">
    <div class="empty-glyph">&#8984;</div>
    <h2>把任务交给 Agent</h2>
    <p>读取文件、修改代码、运行命令，全程可见、可批准、可回放。</p>
    <div class="suggestions">
      <button class="suggestion">看看这个仓库的结构</button>
      <button class="suggestion">帮我检查 Cargo.toml</button>
      <button class="suggestion">给项目写一份说明</button>
    </div>
  </div>`;

const S = {
  sessions: [], groups: [], activeWorkspaceId: '', currentId: null,
  // Sidebar search jump: { sessionId, seq } set when a hit opens another
  // session, consumed by transcript.js at `replay_end`.
  pendingJump: null,
  es: null, lastSeq: 0, config: null, settings: null,
  busy: false, tab: 'files', streaming: null, replaying: true,
  settingsTab: 'models',
  tools: [], toolIndex: new Map(), approvals: new Map(), diffs: [],
  // Structured interaction state, driven by the event stream so replay works.
  // `todos` is the latest checklist; `questions` maps request_id -> card node.
  todos: [], todoCard: null, questions: new Map(),
  // Sub-agent summary cards: run_id -> card node. The child itself is a real
  // session, reachable from the card.
  subagents: new Map(),
  // Trajectory trace: every transcript-worthy event (user / assistant / thinking
  // / tool / context) in order, plus a seq -> trace-index map for in-place updates.
  // Kept separate from S.tools (which stays tool-only, feeding the badge).
  trace: [], traceIndex: new Map(), thinkingEntry: null, thinkingCard: null,
  // Monotonic key sequence for acp_* trace rows: each ACP message/thought/plan
  // event gets its own timeline row in event order instead of merging into the
  // first row that shared its fixed key (which froze rows at an early position).
  acpEventSeq: 0,
  // Rolling merge state: consecutive acp_message / acp_thought chunks share one
  // timeline row (see applyEvent) until the streak is broken. See
  // breakAcpStreak() for the events that end it.
  acpMsgKey: null, acpMsgText: '', acpThKey: null, acpThText: '',
  // Model that produced the latest assistant / thinking step. Tool rows have no
  // model in their own payload (the call is attributed to the model that
  // requested it), so they inherit this value.
  traceModel: '',
  // How many trace rows the timeline pane currently has appended. Lets
  // renderTimeline() append only the new rows during replay instead of
  // rebuilding the whole list per event. Reset on session switch (sessions.js).
  traceRendered: 0,
  domCounter: 0, tree: [], selectedFile: null,
  // Workspace-relative path of the file currently shown in the preview pane.
  // Lets the selection toolbar build an `@path:line` reference for the composer.
  currentPreviewRef: null,
  // Object URL of the image currently shown in the file preview, revoked when
  // the preview is replaced so blob memory isn't leaked on every image click.
  previewImageUrl: null,
  contextStats: null, // last-loaded context-stats payload for the stats pane
  treeRoot: '', treeChildren: new Map(), treeExpanded: new Set(), treeLoading: new Set(),
  uploadDir: '', // target directory (workspace-relative, '' = root) for uploads / new folder
  mcpExpanded: new Set(), mcpTools: new Map(),
  // What the current session's cached Agent actually connected, taken from its
  // last `agents_loaded` event (status/tools/error per server). The capabilities
  // pane shows this instead of guessing: the Agent and its MCP connections are
  // cached per session, so this is the only authoritative signal. Reset on
  // session switch (see sessions.js selectSession).
  buildServers: new Map(), buildErrors: [], buildAt: 0,
  // Images staged for the next prompt (multimodal input). Each entry:
  // { dataUrl, mime, data } where data is raw base64 (no data: prefix).
  // Cleared after a successful send.
  pendingImages: [],
  // Git panel read-only state (dsh-git status/diff/log port).
  gitStatus: null, gitLog: [],
  // Frontend plugins are loaded at boot; renderers register on RcodePlugins.
  plugins: [],
  // Managed capabilities (admin panel): the loaded list plus any in-progress
  // version-history panel. Populated on demand when the admin opens the
  // MCP / Skills / 授权 settings tabs.
  managed: { mcp: [], skills: [], grants: [] },
  versionPanel: null,
  grantUser: '',
  // Workspace-scoped capabilities (admin only). Reloaded whenever the
  // capabilities pane refreshes or the active workspace changes.
  workspaceCaps: { mcp: [], skills: [] },
};

// ── helpers ────────────────────────────────────────────────────────────────
async function api(path, options = {}) {
  const opts = { headers: { 'content-type': 'application/json' }, ...options };
  const res = await fetch(path, opts);
  const data = await res.json().catch(() => ({}));
  if (res.status === 401 && !path.startsWith('/api/auth/')) {
    // Session expired: surface the login overlay instead of a quiet failure.
    console.warn('[AUTH-DBG] api 401 -> handleUnauthorized:', path, data);
    if (typeof handleUnauthorized === 'function') handleUnauthorized();
  }
  if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
  return data;
}

function esc(value) {
  return String(value ?? '').replace(/[&<>"']/g, (c) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
  })[c]);
}

function resultText(result) {
  if (!result) return '';
  if (typeof result === 'string') return result;
  if (Array.isArray(result.content)) {
    return result.content.map((c) => typeof c === 'string' ? c : (c && c.text) || '').join('\n');
  }
  return JSON.stringify(result, null, 2);
}

function argSummary(name, args) {
  if (!args || typeof args !== 'object') return '';
  if (args.path) return String(args.path);
  if (args.command) return String(args.command);
  if (args.pattern) return String(args.pattern);
  return JSON.stringify(args).slice(0, 90);
}

/// The model's stated purpose for a tool call (`reason` argument, injected by
/// the guarded tool wrapper). Display-only: it is stripped before execution
/// but stays in the recorded args, so replay and history show it too.
function toolReason(args) {
  if (!args || typeof args !== 'object') return '';
  return typeof args.reason === 'string' ? args.reason.trim() : '';
}

function fmtMs(ms) { return Number(ms) < 1000 ? `${ms}ms` : `${(ms / 1000).toFixed(1)}s`; }
function fmtTime(ts) {
  try { return new Date(ts).toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' }); }
  catch (_) { return ''; }
}
function glyph(name) { return (name || '?').charAt(0).toUpperCase(); }

// ── task checklist row rendering (shared) ──────────────────────────────────
// Both the transcript card (transcript.js) and the inspector "任务" pane
// (panels.js) render the same three-state checklist rows. This builds them
// from S.todos so any state update lands in both views.
function todoListHtml(list) {
  const dot = { pending: '○', in_progress: '◐', completed: '✓' };
  return (Array.isArray(list) ? list : []).map((t) => {
    if (!t || typeof t.content !== 'string') return '';
    const status = ['pending', 'in_progress', 'completed'].includes(t.status) ? t.status : 'pending';
    return `<li class="todo-item todo-${status}">`
      + `<span class="todo-dot">${dot[status]}</span><span class="todo-text">${esc(t.content)}</span></li>`;
  }).join('');
}
function todoDoneCount(list) {
  return (Array.isArray(list) ? list : []).filter((t) => t && t.status === 'completed').length;
}

// ── theme (dark default / light) ───────────────────────────────────────────
// Palettes live in style.css under :root and :root[data-theme="light"]. The
// choice is per browser (localStorage), not a server-side setting.
const THEME_KEY = 'rcode-theme';

function currentTheme() {
  return document.documentElement.dataset.theme === 'light' ? 'light' : 'dark';
}

// Mermaid bakes its theme into the SVG, so markdown.js and applyTheme share
// this config to keep diagrams in step with the page.
function mermaidConfig(theme) {
  return { startOnLoad: false, securityLevel: 'strict', theme: theme === 'light' ? 'default' : 'dark' };
}

function applyTheme(theme, persist = true) {
  const next = theme === 'light' ? 'light' : 'dark';
  document.documentElement.dataset.theme = next;
  if (persist) {
    try { localStorage.setItem(THEME_KEY, next); } catch (_) {}
  }
  const btn = $('#btn-theme');
  if (btn) {
    // Icons are inline SVGs toggled by CSS via [data-theme]; keep the tooltip in sync.
    btn.title = next === 'light' ? '切换到暗色主题' : '切换到亮色主题';
  }
  // Re-render already-drawn diagrams with the new palette; their source stays
  // in the hidden .mermaid-src sibling, so this is lossless.
  if (window.mermaid) {
    try { window.mermaid.initialize(mermaidConfig(next)); } catch (_) {}
  }
  if (typeof renderDiagrams === 'function') {
    $$('.mermaid-render').forEach((node) => {
      delete node.dataset.done;
      node.innerHTML = '';
    });
    renderDiagrams(document);
  }
}

function toggleTheme() {
  applyTheme(currentTheme() === 'light' ? 'dark' : 'light');
}

function setState(state, text) {
  const el = $('#run-state');
  const cls = state === 'running' ? 'running' : state === 'retry' ? 'retry' : 'idle';
  el.className = `state ${cls}`;
  el.innerHTML = `<i></i> ${esc(text || (cls === 'idle' ? '空闲' : '运行中'))}`;
  S.busy = cls !== 'idle';
  $('#btn-cancel').disabled = !S.busy;
  $('#btn-send').disabled = S.busy;
  if (typeof syncVoiceDisabled === 'function') syncVoiceDisabled();
}

// ── trajectory trace ───────────────────────────────────────────────────────
// A transcript-wide record of "what happened, in order": user prompts,
// assistant replies, thinking, tool calls and context notes. The timeline
// pane renders it (with a density strip) instead of a bare tool list.
const TRACE_KIND = {
  user:      { label: '用户',   cls: 'user' },
  assistant: { label: '助手',   cls: 'assistant' },
  thinking:  { label: '思考',   cls: 'thinking' },
  tool:      { label: '工具',   cls: 'tool' },
  context:   { label: '上下文', cls: 'context' },
  memory:    { label: '记忆',   cls: 'memory' },
  // An external ACP agent took over this session: its output and tool calls
  // are shown as a separate lane so they never mix with the built-in agent.
  acp:       { label: 'ACP',    cls: 'acp' },
};

/// Append a new trace entry (or update an existing one addressed by `key`).
/// Returns the entry. `key` lets streaming events (message_delta / thinking_delta
/// / tool_update) mutate one entry instead of appending a new row per delta.
/// Timing always uses the browser clock (`Date.now()`), never the server `ts`,
/// so start/end/duration stay on one clock and never go negative.
function tracePush(kind, data = {}, key = null) {
  let entry;
  if (key && S.traceIndex.has(key)) {
    entry = S.trace[S.traceIndex.get(key)];
    Object.assign(entry, { kind }, data);
    // Streaming/tool updates mutate an already-rendered row; the timeline's
    // incremental append path only adds new rows, so patch this one in place.
    if (typeof refreshTraceRow === 'function') refreshTraceRow(entry);
    scheduleTimeline();
    return entry;
  }
  // Adding a new step: close any previous instantaneous step that never got an
  // explicit end event (user prompt / context note), so only genuinely active
  // steps (streaming assistant/thinking, running tool) stay at "进行中".
  traceClose();

  entry = {
    kind, order: S.trace.length + 1,
    startedAt: Date.now(), endedAt: 0, duration: 0, dom: '',
    text: '', name: '', args: null, state: '',
    ...data,
  };
  if (!entry.startedAt) entry.startedAt = Date.now();
  if (key) S.traceIndex.set(key, S.trace.length);
  S.trace.push(entry);
  scheduleTimeline();
  return entry;
}

/// Mark an entry finished (records end time + clamped duration).
function traceEnd(entry, ts = Date.now()) {
  if (!entry) return;
  entry.endedAt = ts;
  if (!entry.startedAt || entry.startedAt > ts) entry.startedAt = ts;
  entry.duration = Math.max(0, ts - entry.startedAt);
  if (typeof refreshTraceRow === 'function') refreshTraceRow(entry);
  scheduleTimeline();
}

/// Close the most recent still-open entry, if nothing else is actively running.
/// Instantaneous steps (user prompt / a reasoning turn / a finished tool) have
/// no explicit end event, so without this they would sit at "进行中" forever
/// even after later steps complete. Streaming entries (assistant / thinking) and
/// running tools are excluded — they close via traceEnd when their stream ends.
function traceClose() {
  for (let i = S.trace.length - 1; i >= 0; i--) {
    const e = S.trace[i];
    if (e.endedAt) return;
    const streaming = (e.kind === 'assistant' || e.kind === 'thinking') ||
      (e.kind === 'tool' && (e.state === 'run' || e.state === 'wait'));
    if (streaming) return;
    traceEnd(e);
    return;
  }
}

/// Break the ACP rolling-merge streak(s).
///
/// The external agent streams `agent_message_chunk` / `agent_thought_chunk`
/// as many tiny events. Consecutive chunks of the same kind share one timeline
/// row (see applyEvent) so the timeline stays cheap — but the streak must end
/// whenever the event order really breaks: a tool call, a plan / mode change,
/// a chunk of the other kind, or a takeover boundary. Otherwise the next burst
/// is merged into an older row that sits earlier in the order, and all the
/// agent's output ends up in one place.
///
/// `kind` is 'message' | 'thought' | 'all'.
function breakAcpStreak(kind = 'all') {
  if (kind === 'all' || kind === 'message') { S.acpMsgKey = null; S.acpMsgText = ''; }
  if (kind === 'all' || kind === 'thought') { S.acpThKey = null; S.acpThText = ''; }
}

// Streaming deltas fire many times a second; coalesce re-renders into one
// animation frame so the timeline stays cheap without losing the final state.
// Skip entirely while the timeline pane is hidden: renderTimeline() early-returns
// when shown via a direct call, but a scheduled rAF would still fire one full
// rebuild after every tool / approval / trace event during a long replay — the
// main cause of the page locking up when switching into a many-step session.
// switchTab('timeline') re-renders once on show, so nothing is lost.
let timelineScheduled = false;
function scheduleTimeline() {
  if (S.tab !== 'timeline') return;
  if (timelineScheduled) return;
  timelineScheduled = true;
  requestAnimationFrame(() => {
    timelineScheduled = false;
    if (S.tab !== 'timeline') return;
    renderTimeline();
  });
}
