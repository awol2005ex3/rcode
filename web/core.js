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
  'agents_loaded', 'replay_end',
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
  es: null, lastSeq: 0, config: null, settings: null,
  busy: false, tab: 'timeline', streaming: null, replaying: true,
  settingsTab: 'models',
  tools: [], toolIndex: new Map(), approvals: new Map(), diffs: [],
  domCounter: 0, tree: [], selectedFile: null,
  treeRoot: '', treeChildren: new Map(), treeExpanded: new Set(), treeLoading: new Set(),
  uploadDir: '', // target directory (workspace-relative, '' = root) for uploads / new folder
  mcpExpanded: new Set(), mcpTools: new Map(),
};

// ── helpers ────────────────────────────────────────────────────────────────
async function api(path, options = {}) {
  const opts = { headers: { 'content-type': 'application/json' }, ...options };
  const res = await fetch(path, opts);
  const data = await res.json().catch(() => ({}));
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

function fmtMs(ms) { return Number(ms) < 1000 ? `${ms}ms` : `${(ms / 1000).toFixed(1)}s`; }
function fmtTime(ts) {
  try { return new Date(ts).toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' }); }
  catch (_) { return ''; }
}
function glyph(name) { return (name || '?').charAt(0).toUpperCase(); }

function setState(state, text) {
  const el = $('#run-state');
  const cls = state === 'running' ? 'running' : state === 'retry' ? 'retry' : 'idle';
  el.className = `state ${cls}`;
  el.innerHTML = `<i></i> ${esc(text || (cls === 'idle' ? '空闲' : '运行中'))}`;
  S.busy = cls !== 'idle';
  $('#btn-cancel').disabled = !S.busy;
  $('#btn-send').disabled = S.busy;
}
