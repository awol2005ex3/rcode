'use strict';

/* rcode Web client — SSE replay + live rendering over the rpi agent event log */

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
  tools: [], toolIndex: new Map(), approvals: new Map(), diffs: [],
  domCounter: 0, tree: [], selectedFile: null,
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

function md(source) {
  const lines = String(source ?? '').split('\n');
  const out = [];
  let inCode = false, codeLang = '', codeBuf = [], inList = false;
  const inline = (text) => esc(text)
    .replace(/`([^`]+)`/g, '<code class="inline">$1</code>')
    .replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');
  const closeList = () => { if (inList) { out.push('</ul>'); inList = false; } };
  for (const line of lines) {
    if (line.startsWith('```')) {
      if (!inCode) { closeList(); inCode = true; codeLang = line.slice(3).trim(); codeBuf = []; }
      else {
        inCode = false;
        out.push(`<pre class="code"><div class="code-lang">${esc(codeLang || 'text')}</div><code>${esc(codeBuf.join('\n'))}</code></pre>`);
      }
      continue;
    }
    if (inCode) { codeBuf.push(line); continue; }
    const heading = line.match(/^(#{1,3}) (.*)$/);
    if (heading) { closeList(); out.push(`<h${heading[1].length}>${inline(heading[2])}</h${heading[1].length}>`); continue; }
    if (/^[-*] /.test(line)) {
      if (!inList) { out.push('<ul>'); inList = true; }
      out.push(`<li>${inline(line.slice(2))}</li>`);
      continue;
    }
    closeList();
    out.push(line.trim() === '' ? '' : `<p>${inline(line)}</p>`);
  }
  closeList();
  if (inCode) out.push(`<pre class="code"><div class="code-lang">${esc(codeLang || 'text')}</div><code>${esc(codeBuf.join('\n'))}</code></pre>`);
  return out.join('\n').replace(/\n{2,}/g, '\n');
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

let scrollScheduled = false;
function scrollToBottom() {
  if (scrollScheduled) return;
  scrollScheduled = true;
  requestAnimationFrame(() => {
    const t = $('#transcript');
    t.scrollTop = t.scrollHeight;
    scrollScheduled = false;
  });
}

function transcriptEl() {
  let inner = $('#transcript-inner');
  if (!inner) {
    const empty = $('#empty-state');
    if (empty) empty.remove();
    inner = document.createElement('div');
    inner.className = 'transcript-inner';
    inner.id = 'transcript-inner';
    $('#transcript').appendChild(inner);
  }
  return inner;
}

function appendNode(node) { transcriptEl().appendChild(node); scrollToBottom(); return node; }

function appendHtml(html, className = 'msg') {
  const node = document.createElement('div');
  node.className = className;
  node.innerHTML = html;
  return appendNode(node);
}

function appendNote(text, kind = '') {
  appendHtml(`<span>${esc(text)}</span>`, `system-note ${kind}`);
}

// A streaming message node may have been replaced (session switch / replay),
// so never assume its markdown child still exists.
function streamingMd() {
  if (!S.streaming || !S.streaming.el) return null;
  return S.streaming.el.querySelector('.md');
}

function resetTranscript() {
  $('#transcript').innerHTML = EMPTY_HTML;
  bindSuggestions();
}

function bindSuggestions() {
  $$('.suggestion').forEach((btn) => {
    btn.onclick = () => { $('#prompt').value = btn.textContent.trim(); sendPrompt(); };
  });
}

// ── state / config / sessions ──────────────────────────────────────────────
function setState(state, text) {
  const el = $('#run-state');
  const cls = state === 'running' ? 'running' : state === 'retry' ? 'retry' : 'idle';
  el.className = `state ${cls}`;
  el.innerHTML = `<i></i> ${esc(text || (cls === 'idle' ? '空闲' : '运行中'))}`;
  S.busy = cls !== 'idle';
  $('#btn-cancel').disabled = !S.busy;
  $('#btn-send').disabled = S.busy;
}

async function loadConfig() {
  S.config = await api('/api/config');
  const c = S.config;
  $('#model-chip').textContent = c.provider === 'faux' ? 'faux · 离线演示' : `${c.provider} · ${c.model_id}`;
  $('#mode-label').textContent = c.provider === 'faux' ? 'faux · 离线演示' : 'openai · 真实模型';
  $('#mode-dot').className = `dot ${c.provider === 'faux' ? '' : 'live'}`;
}

async function loadSessions() {
  const data = await api('/api/sessions');
  S.groups = data.groups || [];
  S.sessions = S.groups.flatMap((g) => g.sessions || []);
  S.activeWorkspaceId = data.active_workspace_id || '';
  renderSessions();
}

function sessionItemHtml(s) {
  return `
    <div class="session-item ${s.id === S.currentId ? 'active' : ''}" data-id="${esc(s.id)}">
      <span class="s-icon">&#9671;</span>
      <span class="s-title">${esc(s.title)}</span>
      <span class="s-time">${fmtTime(s.created_at)}</span>
      <span class="s-actions">
        <button class="s-act" data-act="rename" title="重命名">&#9998;</button>
        <button class="s-act delete" data-act="delete" title="删除会话">&#10005;</button>
      </span>
    </div>`;
}

function renderSessions() {
  const list = $('#session-list');
  const current = S.sessions.find((s) => s.id === S.currentId);
  if (current) $('#session-title').textContent = current.title;
  if (!S.groups.length) {
    list.innerHTML = '<div class="pane-empty">暂无工作区，请在设置中添加</div>';
    return;
  }
  list.innerHTML = S.groups.map((g) => `
    <div class="session-group">
      <div class="group-head ${g.active ? 'active' : ''}" title="${esc(g.path)}">
        <span class="g-dot"></span><span class="g-name">${esc(g.name)}</span>
        ${g.active
          ? '<span class="g-current">当前</span>'
          : `<button class="g-activate" data-ws="${esc(g.id)}">切换</button>`}
      </div>
      ${(g.sessions || []).length
        ? (g.sessions || []).map(sessionItemHtml).join('')
        : '<div class="group-empty">暂无会话</div>'}
    </div>`).join('');
  list.querySelectorAll('.session-item').forEach((el) => {
    const meta = S.sessions.find((s) => s.id === el.dataset.id);
    el.onclick = () => selectSession(el.dataset.id);
    el.querySelectorAll('[data-act]').forEach((btn) => {
      btn.onclick = (e) => {
        e.stopPropagation();
        if (!meta) return;
        if (btn.dataset.act === 'rename') startRename(el, meta);
        else deleteSession(meta);
      };
    });
  });
  list.querySelectorAll('.g-activate').forEach((btn) => {
    btn.onclick = (e) => { e.stopPropagation(); activateWorkspace(btn.dataset.ws); };
  });
}

async function activateWorkspace(id) {
  try {
    await api(`/api/workspaces/${encodeURIComponent(id)}/activate`, { method: 'POST', body: '{}' });
    S.activeWorkspaceId = id;
    await Promise.all([loadConfig(), loadSessions(), loadTree(), loadCapabilities()]);
    $('#composer-hint').textContent = '已切换当前工作区';
  } catch (err) {
    appendNote(`切换工作区失败：${err.message}`, 'error');
  }
}

// Inline rename: Enter / blur commits, Esc cancels. Re-render afterwards so
// the label always reflects the server-backed meta, even on failure.
function startRename(el, meta) {
  const label = el.querySelector('.s-title');
  if (!label || el.querySelector('.s-edit')) return;
  const input = document.createElement('input');
  input.className = 's-edit';
  input.value = meta.title;
  input.maxLength = 80;
  label.replaceWith(input);
  input.focus();
  input.select();
  let settled = false;
  const finish = async (save) => {
    if (settled) return;
    settled = true;
    const next = input.value.trim();
    if (save && next && next !== meta.title) {
      try {
        await api(`/api/sessions/${encodeURIComponent(meta.id)}`, {
          method: 'PUT', body: JSON.stringify({ title: next }),
        });
        meta.title = next;
        if (S.currentId === meta.id) $('#session-title').textContent = next;
      } catch (err) {
        appendNote(`重命名失败：${err.message}`, 'error');
      }
    }
    try { await loadSessions(); } catch (_) { renderSessions(); }
  };
  input.onclick = (e) => e.stopPropagation();
  input.onkeydown = (e) => {
    e.stopPropagation();
    if (e.key === 'Enter') { e.preventDefault(); finish(true); }
    else if (e.key === 'Escape') { e.preventDefault(); finish(false); }
  };
  input.onblur = () => finish(true);
}

async function deleteSession(meta) {
  if (!window.confirm(`删除会话「${meta.title}」？\n该会话的事件日志与上下文会一并删除，不可恢复。`)) return;
  try {
    await api(`/api/sessions/${encodeURIComponent(meta.id)}`, { method: 'DELETE' });
    const wasCurrent = S.currentId === meta.id;
    if (wasCurrent && S.es) { S.es.close(); S.es = null; }
    await loadSessions();
    if (wasCurrent) {
      S.currentId = null;
      const next = S.sessions[0] || await createSession();
      selectSession(next.id);
    }
  } catch (err) {
    appendNote(`删除失败：${err.message}`, 'error');
  }
}

async function createSession() {
  const meta = await api('/api/sessions', { method: 'POST', body: JSON.stringify({ title: '新会话' }) });
  await loadSessions();
  return meta;
}

async function selectSession(id) {
  let meta = S.sessions.find((s) => s.id === id);
  if (!meta) return;
  // Selecting a session from another workspace also makes that workspace
  // active, so the file tree and new sessions follow the conversation.
  if (meta.workspace_id && meta.workspace_id !== S.activeWorkspaceId) {
    try {
      await api(`/api/workspaces/${encodeURIComponent(meta.workspace_id)}/activate`, {
        method: 'POST', body: '{}',
      });
      S.activeWorkspaceId = meta.workspace_id;
      await loadConfig();
      await loadSessions();
      await loadTree();
      await loadCapabilities();
      meta = S.sessions.find((s) => s.id === id) || meta;
    } catch (err) {
      appendNote(`切换工作区失败：${err.message}`, 'error');
    }
  }
  if (S.es) { S.es.close(); S.es = null; }
  S.currentId = id;
  S.lastSeq = 0;
  S.tools = []; S.toolIndex = new Map(); S.approvals = new Map(); S.diffs = [];
  S.streaming = null; S.domCounter = 0; S.selectedFile = null;
  S.replaying = true;
  resetTranscript();
  $('#session-title').textContent = meta.title;
  renderSessions();
  renderTimeline(); renderChanges();
  setState('idle', '空闲');
  $('#composer-hint').textContent = '回放事件流中…';
  connect(id);
}

function connect(id) {
  const url = `/api/sessions/${encodeURIComponent(id)}/events?since=${S.lastSeq}`;
  const es = new EventSource(url);
  S.es = es;
  EVENT_KINDS.forEach((kind) => {
    es.addEventListener(kind, (raw) => {
      let event;
      try { event = JSON.parse(raw.data); } catch (_) { return; }
      try { applyEvent(event); } catch (err) { console.warn('event render failed', kind, err); }
    });
  });
  es.onopen = () => { $('#composer-hint').textContent = 'rpi-agent · 事件流已连接'; };
  es.onerror = () => { $('#composer-hint').textContent = '连接中断，自动重连中…'; };
}

// ── event application (also used for replay) ───────────────────────────────
function applyEvent(event) {
  if (event.type === 'replay_end') {
    if (S.replaying) {
      // An approval left open by a previous process can no longer be answered.
      for (const [rid, card] of S.approvals) {
        const actions = card.querySelector('.approval-actions');
        if (actions) actions.innerHTML = '<span class="hint">审批已失效，请重新发起任务</span>';
        card.style.opacity = '.72';
        card.dataset.resolved = '1';
        S.approvals.delete(rid);
      }
    }
    S.replaying = false;
    setState(event.payload && event.payload.running ? 'running' : 'idle',
      event.payload && event.payload.running ? '运行中（已恢复）' : '空闲');
    $('#composer-hint').textContent = 'rpi-agent · 事件流已连接';
    return;
  }
  if (!event.seq || event.seq <= S.lastSeq) return;
  S.lastSeq = event.seq;
  const p = event.payload || {};

  switch (event.type) {
    case 'session_created':
      appendNote(`会话已创建 · 工作区 ${p.workspace || ''}`);
      break;
    case 'user_message':
      appendHtml(`<div class="bubble"><span class="who">你</span>${esc(p.text || '')}</div>`, 'msg msg-user');
      S.streaming = null;
      break;
    case 'status':
      setState(p.state, p.text);
      break;
    case 'message_start':
      if (p.kind === 'assistant') {
        const node = appendHtml(
          `<div class="who">rcode</div><div class="md"><span class="caret"></span></div>`,
          'msg msg-assistant');
        S.streaming = { el: node, text: '' };
      }
      break;
    case 'message_delta':
      if (S.streaming) {
        S.streaming.text += p.delta || '';
        const target = streamingMd();
        if (target) target.innerHTML = md(S.streaming.text) + '<span class="caret"></span>';
        scrollToBottom();
      }
      break;
    case 'message_end':
      if (p.kind === 'assistant') {
        if (!S.streaming) {
          const node = appendHtml(`<div class="who">rcode</div><div class="md"></div>`, 'msg msg-assistant');
          S.streaming = { el: node, text: '' };
        }
        const target = streamingMd();
        if (target) target.innerHTML = md(p.text || S.streaming.text);
        S.streaming = null;
        scrollToBottom();
      }
      break;
    case 'tool_start':
      startTool(p);
      break;
    case 'tool_update': {
      const item = S.toolIndex.get(p.id);
      if (item) { item.text = resultText(p.partial); updateToolCard(item); }
      break;
    }
    case 'tool_end': {
      let item = S.toolIndex.get(p.id);
      if (!item) item = startTool({ id: p.id, name: p.name, args: {} });
      item.state = p.is_error ? 'err' : 'ok';
      item.duration = p.duration_ms || 0;
      item.text = resultText(p.result);
      updateToolCard(item);
      renderTimeline();
      break;
    }
    case 'approval_request':
      showApproval(p);
      break;
    case 'approval_resolved':
      resolveApprovalCard(p);
      break;
    case 'diff':
      addDiff(event.seq, p.diff || {});
      break;
    case 'agent_end':
      if (S.streaming) {
        const target = streamingMd();
        if (target) target.innerHTML = md(S.streaming.text);
        S.streaming = null;
      }
      break;
    case 'error':
      appendNote(p.message || '发生错误', 'error');
      break;
    case 'cancelled':
      appendNote(p.text || '任务已中断', 'warn');
      setState('idle', '已中断');
      break;
    case 'agents_loaded': {
      const skills = (p.skills || []).length;
      const mcpTools = (p.mcp_tools || []).length;
      const problems = (p.errors || []).length;
      let note = `已加载 ${skills} 个技能、${mcpTools} 个 MCP 工具`;
      if (problems) note += `（${problems} 条配置或连接提示，见「能力」面板）`;
      appendNote(note, problems ? 'warn' : '');
      if (S.tab === 'agents') loadCapabilities();
      break;
    }
    default:
      break;
  }
}

// ── tool cards & timeline ──────────────────────────────────────────────────
function startTool(p) {
  const item = {
    id: p.id || `t-${++S.domCounter}`, name: p.name || 'tool', args: p.args || {},
    state: 'run', duration: 0, text: '', dom: `toolcard-${++S.domCounter}`,
    order: S.tools.length + 1,
  };
  S.tools.push(item);
  S.toolIndex.set(item.id, item);
  const card = document.createElement('div');
  card.className = 'tool-card pending';
  card.id = item.dom;
  item.el = card;
  updateToolCard(item);
  appendNode(card);
  renderTimeline();
  return item;
}

function updateToolCard(item) {
  const open = item.el.classList.contains('open');
  const cls = item.state === 'run' ? 'pending' : item.state === 'err' ? 'error' : 'done';
  const stateText = { run: '运行中', ok: '完成', err: '失败', wait: '待批准' }[item.state] || '运行中';
  const stateCls = { run: 'run', ok: 'ok', err: 'err', wait: 'wait' }[item.state] || 'run';
  const args = JSON.stringify(item.args, null, 2);
  item.el.className = `tool-card ${cls}${open ? ' open' : ''}`;
  item.el.innerHTML = `
    <div class="tool-head">
      <span class="tool-glyph">${glyph(item.name)}</span>
      <span class="tool-name">${esc(item.name)}</span>
      <span class="tool-summary">${esc(argSummary(item.name, item.args))}</span>
      ${item.state === 'ok' || item.state === 'err' ? `<span class="tool-ms">${fmtMs(item.duration)}</span>` : ''}
      <span class="tool-status ${stateCls}">${stateText}</span>
    </div>
    <div class="tool-body">
      <div class="tool-label">参数</div>
      <pre>${esc(args)}</pre>
      <div class="tool-label">输出</div>
      <pre>${esc(item.text || '（暂无输出）')}</pre>
    </div>`;
  item.el.querySelector('.tool-head').onclick = () => item.el.classList.toggle('open');
}

function renderTimeline() {
  $('#badge-tools').textContent = S.tools.length;
  const pane = $('#pane-timeline');
  if (!S.tools.length) {
    pane.innerHTML = '<div class="pane-empty">还没有工具调用<br>发送一条任务后，这里会记录每一步</div>';
    return;
  }
  pane.innerHTML = `<div class="pane-title">本轮工具轨迹 · ${S.tools.length} 次调用</div>` +
    S.tools.map((item) => `
      <div class="tl-item" data-dom="${esc(item.dom)}">
        <span class="tl-num">${item.order}</span>
        <span class="tl-body">
          <span class="tl-name">${esc(item.name)}</span>
          <span class="tl-sub">${esc(argSummary(item.name, item.args))}${item.duration ? ` · ${fmtMs(item.duration)}` : ''}</span>
        </span>
        <span class="tl-state ${{ run: 'run', ok: 'ok', err: 'err', wait: 'wait' }[item.state]}">${item.state === 'ok' ? '✓' : item.state === 'err' ? '✕' : item.state === 'wait' ? '⏸' : '◌'}</span>
      </div>`).join('');
  pane.querySelectorAll('.tl-item').forEach((el) => {
    el.onclick = () => {
      const card = document.getElementById(el.dataset.dom);
      if (card) { card.classList.add('open'); card.scrollIntoView({ behavior: 'smooth', block: 'center' }); }
    };
  });
}

// ── approvals ──────────────────────────────────────────────────────────────
function showApproval(p) {
  const item = S.toolIndex.get(p.tool_call_id);
  if (item && item.state === 'run') { item.state = 'wait'; updateToolCard(item); renderTimeline(); }
  const card = document.createElement('div');
  card.className = 'approval-card';
  card.dataset.requestId = p.request_id;
  card.innerHTML = `
    <div class="approval-head">&#9888; 需要批准：${esc(p.reason || '敏感操作')}
      <span class="pill">${esc(p.tool_name || '')}</span></div>
    <p>Agent 请求执行 <strong>${esc(p.tool_name)}</strong>，确认后才会在工作区实际运行。</p>
    <pre>${esc(JSON.stringify(p.args || {}, null, 2))}</pre>
    <div class="approval-actions">
      <button class="btn small allow" data-allow="1">允许执行</button>
      <button class="btn small" data-allow="0">拒绝</button>
      <span class="spacer"></span>
      <span class="hint">可在设置中开启自动批准</span>
    </div>`;
  const rid = p.request_id;
  if (S.replaying) {
    // Historical approvals from the replay must not look actionable.
    const actions = card.querySelector('.approval-actions');
    if (actions) actions.innerHTML = '<span class="hint">历史审批 · 仅回放</span>';
  } else {
    card.querySelectorAll('button[data-allow]').forEach((btn) => {
      btn.onclick = async () => {
        const allow = btn.dataset.allow === '1';
        btn.disabled = true;
        try {
          const res = await api(`/api/sessions/${encodeURIComponent(S.currentId)}/approve`, {
            method: 'POST', body: JSON.stringify({ request_id: rid, allow }),
          });
          // `approval_resolved` may arrive over SSE before this response.
          // The card can already be settled, so stay idempotent and null-safe.
          if (card.dataset.resolved !== '1') {
            const actions = card.querySelector('.approval-actions');
            if (actions) {
              actions.innerHTML = `<span class="hint">${
                res && res.ok === false ? '该审批已处理' : allow ? '已批准，等待执行…' : '已拒绝'
              }</span>`;
            }
          }
        } catch (err) {
          appendNote(`审批提交失败：${err.message}`, 'error');
          btn.disabled = false;
        }
      };
    });
  }
  S.approvals.set(rid, card);
  appendNode(card);
}

function resolveApprovalCard(p) {
  const card = S.approvals.get(p.request_id);
  if (card) {
    // Keep the `.approval-actions` container alive: the in-flight approve
    // request may resolve after this SSE event and still writes into it.
    card.dataset.resolved = '1';
    card.style.opacity = '.72';
    const head = card.querySelector('.approval-head');
    if (head) {
      head.innerHTML = `${p.allow ? '✓ 已批准' : '✕ 未执行'} · ${esc(p.reason || '')}
        <span class="pill">${esc(p.tool_name || '')}</span>`;
    }
    const actions = card.querySelector('.approval-actions');
    if (actions) {
      actions.innerHTML = `<span class="hint">${p.allow ? '工具已开始执行' : '已拒绝，工具未执行'}</span>`;
    }
    S.approvals.delete(p.request_id);
  }
  const item = S.toolIndex.get(p.tool_call_id);
  if (item && item.state === 'wait') { item.state = 'run'; updateToolCard(item); renderTimeline(); }
}

// ── diffs ──────────────────────────────────────────────────────────────────
function addDiff(seq, diff) {
  S.diffs.push({ seq, diff });
  $('#badge-diffs').textContent = S.diffs.length;
  const card = appendHtml(`
    <span class="d-tag">DIFF</span>
    <span class="d-path">${esc(diff.path || '')}</span>
    <span class="add">+${diff.added || 0}</span>
    <span class="del">-${diff.removed || 0}</span>`, 'diff-summary');
  card.onclick = () => {
    switchTab('changes');
    setTimeout(() => {
      const target = document.getElementById(`change-${seq}`);
      if (target) { target.classList.add('open'); target.scrollIntoView({ behavior: 'smooth', block: 'center' }); }
    }, 30);
  };
  renderChanges();
}

function renderChanges() {
  $('#badge-diffs').textContent = S.diffs.length;
  const pane = $('#pane-changes');
  if (!S.diffs.length) {
    pane.innerHTML = '<div class="pane-empty">本会话还没有文件变更<br>写文件后会自动生成 diff</div>';
    return;
  }
  pane.innerHTML = `<div class="pane-title">变更记录 · ${S.diffs.length} 个文件</div>` +
    S.diffs.map(({ seq, diff }) => `
      <div class="change-card" id="change-${seq}">
        <div class="change-head">
          <span class="c-path">${esc(diff.path || '')}</span>
          <span class="add">+${diff.added || 0}</span>
          <span class="del">-${diff.removed || 0}</span>
        </div>
        <div class="change-body">${(diff.lines || []).map((l) => `
          <div class="diff-line ${esc(l.type)}"><span class="mk">${esc(l.marker)}</span><span>${esc(l.text)}</span></div>`).join('')}
        </div>
      </div>`).join('');
  pane.querySelectorAll('.change-head').forEach((el) => {
    el.onclick = () => el.parentElement.classList.toggle('open');
  });
}

// ── workspace files ────────────────────────────────────────────────────────
function treeHtml(items) {
  return items.map((i) => `
    <div class="tree-row ${i.dir ? 'dir' : ''}" data-path="${esc(i.path)}" style="padding-left:${6 + Number(i.depth || 0) * 12}px">
      <span class="t-glyph">${i.dir ? '&#9656;' : '&#183;'}</span><span>${esc(i.name)}</span>
    </div>`).join('');
}

async function loadTree() {
  try {
    const data = await api('/api/workspace/tree');
    S.tree = data.items || [];
    $('#side-tree').innerHTML = treeHtml(S.tree) || '<div class="pane-empty">工作区为空</div>';
    $('#pane-files').innerHTML = `<div class="pane-title">${esc(data.root || '')}</div>
      <div id="pane-tree">${treeHtml(S.tree)}</div>
      <div class="file-preview" id="file-preview"><div class="fp-path">点击任意文件预览内容</div></div>`;
    $$('.tree-row').forEach((el) => { el.onclick = () => openFile(el.dataset.path, el); });
  } catch (err) {
    $('#side-tree').innerHTML = `<div class="pane-empty">${esc(err.message)}</div>`;
  }
}

async function openFile(path, row) {
  try {
    const data = await api(`/api/workspace/file?path=${encodeURIComponent(path)}`);
    S.selectedFile = path;
    $$('.tree-row').forEach((el) => el.classList.toggle('selected', el.dataset.path === path));
    const preview = $('#file-preview');
    if (preview) preview.innerHTML = `<div class="fp-path">${esc(data.path)} · ${data.size} B</div><pre>${esc(data.content)}</pre>`;
    if (row && !$('#pane-files').contains(row)) switchTab('files');
  } catch (err) {
    const preview = $('#file-preview');
    if (preview) preview.innerHTML = `<div class="fp-path">读取失败：${esc(err.message)}</div>`;
  }
}

// ── capabilities (.agents/skills + .agents/mcp.json) ──────────────────────
function renderCapabilities() {
  const d = S.capabilities;
  const pane = $('#pane-agents');
  if (!d || !pane) return;
  const skills = d.skills || [];
  const servers = d.mcp_servers || [];
  const errors = d.errors || [];
  const badge = $('#badge-agents');
  if (badge) badge.textContent = skills.length + servers.filter((s) => !s.disabled).length;

  const roots = (d.roots || []).map((r) => `
    <div class="cap-root">
      <span class="cap-tag">${esc(r.kind)}</span>
      <code>${esc(r.path)}</code>
      <span class="cap-flags">skills ${r.skills ? '✓' : '—'} · mcp.json ${r.mcp ? '✓' : '—'}</span>
    </div>`).join('');
  const skillCards = skills.length ? skills.map((s) => `
    <div class="cap-card">
      <div class="cap-head"><strong>${esc(s.name)}</strong><span class="cap-tag">${esc(s.source)}</span></div>
      <div class="cap-desc">${esc(s.description || '')}</div>
      <code>${esc(s.path)}</code>
    </div>`).join('') : '<div class="pane-empty">未发现技能（skills/&lt;name&gt;/SKILL.md）</div>';
  const serverCards = servers.length ? servers.map((s) => `
    <div class="cap-card">
      <div class="cap-head">
        <strong>${esc(s.name)}</strong>
        <span class="cap-tag">${esc(s.transport)} · ${esc(s.source)}</span>
        ${s.disabled ? '<span class="cap-off">已禁用</span>' : ''}
      </div>
      <div class="cap-desc">${esc(s.status || '待首次提问连接')}${s.error ? ` · ${esc(s.error)}` : ''}</div>
    </div>`).join('') : '<div class="pane-empty">未配置 MCP server</div>';
  const errorBlock = errors.length
    ? `<div class="cap-errors">${errors.map((e) => `<div>· ${esc(e)}</div>`).join('')}</div>` : '';

  pane.innerHTML = `
    <div class="cap-bar">
      <div class="pane-title">能力来源 · ${esc(d.workspace || '')}</div>
      <button id="btn-reload-agents" class="btn ghost small">⟳ 重新加载</button>
    </div>
    <div class="cap-roots">${roots}</div>
    ${errorBlock}
    <div class="pane-title">技能 · ${skills.length}</div>${skillCards}
    <div class="pane-title">MCP 服务 · ${servers.length}</div>${serverCards}
    <div class="cap-foot">技能由 <code>load_skill</code> 按需读取；MCP 工具名带 <code>mcp_</code> 前缀，调用前会弹出审批卡片。</div>`;
  const btn = $('#btn-reload-agents');
  if (btn) btn.onclick = reloadCapabilities;
}

async function loadCapabilities() {
  try {
    S.capabilities = await api('/api/agents');
    renderCapabilities();
  } catch (err) {
    const pane = $('#pane-agents');
    if (pane) pane.innerHTML = `<div class="pane-empty">读取能力列表失败：${esc(err.message)}</div>`;
  }
}

async function reloadCapabilities() {
  const btn = $('#btn-reload-agents');
  if (btn) { btn.disabled = true; btn.textContent = '重载中…'; }
  try {
    await api('/api/agents', { method: 'POST', body: '{}' });
    appendNote('已清除 Agent 缓存，下一次提问会重新扫描 .agents 并连接 MCP 服务');
    await loadCapabilities();
  } catch (err) {
    appendNote(`重新加载失败：${err.message}`, 'error');
    if (btn) { btn.disabled = false; btn.textContent = '⟳ 重新加载'; }
  }
}

function switchTab(tab) {
  S.tab = tab;
  $$('.tab').forEach((b) => b.classList.toggle('active', b.dataset.tab === tab));
  $$('.pane').forEach((p) => p.classList.toggle('active', p.id === `pane-${tab}`));
  if (tab === 'agents') loadCapabilities();
}

// ── actions ────────────────────────────────────────────────────────────────
async function sendPrompt() {
  const input = $('#prompt');
  const text = input.value.trim();
  if (!text || !S.currentId || S.busy) return;
  input.value = '';
  try {
    await api(`/api/sessions/${encodeURIComponent(S.currentId)}/prompt`, {
      method: 'POST', body: JSON.stringify({ text }),
    });
    // Title may have been renamed server-side; refresh the sidebar.
    setTimeout(async () => { try { await loadSessions(); } catch (_) {} }, 400);
  } catch (err) {
    appendNote(`发送失败：${err.message}`, 'error');
    input.value = text;
  }
}

async function cancelRun() {
  if (!S.currentId) return;
  try {
    await api(`/api/sessions/${encodeURIComponent(S.currentId)}/cancel`, { method: 'POST', body: '{}' });
  } catch (err) { appendNote(`中断失败：${err.message}`, 'error'); }
}

// ── settings (global config.sqlite) ───────────────────────────────────────
function settingsField(kind, idx, field, label, value, opts = {}) {
  const control = opts.options
    ? `<select data-kind="${kind}" data-idx="${idx}" data-field="${field}">${opts.options
        .map(([v, t]) => `<option value="${esc(v)}" ${v === value ? 'selected' : ''}>${esc(t)}</option>`)
        .join('')}</select>`
    : `<input type="${opts.type || 'text'}" data-kind="${kind}" data-idx="${idx}" data-field="${field}"
         value="${esc(value ?? '')}" placeholder="${esc(opts.placeholder || '')}" autocomplete="off" />`;
  return `<label class="field ${opts.wide ? 'wide' : ''}"><span>${esc(label)}</span>${control}</label>`;
}

function renderSettingsList() {
  const st = S.settings;
  if (!st) return;
  const models = st.models || [];
  $('#model-list').innerHTML = models.map((m, i) => `
    <div class="settings-card ${m.id === st.active_model_id ? 'active' : ''}">
      <div class="sc-head">
        <button class="sc-current" data-kind="model" data-idx="${i}">
          ${m.id === st.active_model_id ? '● 当前模型' : '○ 设为当前'}</button>
        <span class="sc-meta">${esc(m.provider)} · ${esc(m.model_id || '—')}</span>
        <button class="sc-del" data-kind="model" data-idx="${i}" title="删除模型">✕</button>
      </div>
      <div class="sc-grid">
        ${settingsField('model', i, 'name', '名称', m.name)}
        ${settingsField('model', i, 'provider', 'Provider', m.provider, {
          options: [['faux', 'faux · 离线演示'], ['openai', 'openai · OpenAI 兼容']],
        })}
        ${settingsField('model', i, 'model_id', '模型 ID', m.model_id, { placeholder: 'deepseek-chat' })}
        ${settingsField('model', i, 'base_url', 'Base URL', m.base_url, { placeholder: 'https://api.deepseek.com/v1' })}
        ${settingsField('model', i, 'api_key',
          `API Key ${m.api_key_set ? `已保存 ${m.api_key_masked}` : '未配置'}`,
          m.api_key || '', { type: 'password', placeholder: '留空不修改 · 输入 - 清除', wide: true })}
      </div>
    </div>`).join('') || '<div class="pane-empty">暂无模型，点右上角新增</div>';

  const workspaces = st.workspaces || [];
  $('#workspace-list').innerHTML = workspaces.map((w, i) => `
    <div class="settings-card ${w.id === st.active_workspace_id ? 'active' : ''}">
      <div class="sc-head">
        <button class="sc-current" data-kind="workspace" data-idx="${i}">
          ${w.id === st.active_workspace_id ? '● 当前工作区' : '○ 设为当前'}</button>
        <span class="sc-meta">${esc(w.path)}</span>
        <button class="sc-del" data-kind="workspace" data-idx="${i}" title="删除工作区">✕</button>
      </div>
      <div class="sc-grid">
        ${settingsField('workspace', i, 'name', '名称', w.name)}
        ${settingsField('workspace', i, 'path', '绝对路径', w.path, { placeholder: 'D:\\workspace_rust\\rcode' })}
      </div>
    </div>`).join('') || '<div class="pane-empty">暂无工作区，点右上角新增</div>';

  $$('#model-list [data-field], #workspace-list [data-field]').forEach((el) => {
    const apply = () => {
      const list = el.dataset.kind === 'model' ? S.settings.models : S.settings.workspaces;
      const item = list[Number(el.dataset.idx)];
      if (item) item[el.dataset.field] = el.value;
    };
    el.oninput = apply;
    el.onchange = apply;
  });
  $$('.sc-current').forEach((btn) => {
    btn.onclick = () => {
      const isModel = btn.dataset.kind === 'model';
      const list = isModel ? S.settings.models : S.settings.workspaces;
      const key = isModel ? 'active_model_id' : 'active_workspace_id';
      const item = list[Number(btn.dataset.idx)];
      if (item) S.settings[key] = item.id;
      renderSettingsList();
    };
  });
  $$('.sc-del').forEach((btn) => {
    btn.onclick = () => {
      const isModel = btn.dataset.kind === 'model';
      const list = isModel ? S.settings.models : S.settings.workspaces;
      const key = isModel ? 'active_model_id' : 'active_workspace_id';
      const [gone] = list.splice(Number(btn.dataset.idx), 1);
      if (gone && S.settings[key] === gone.id) S.settings[key] = list[0]?.id || '';
      renderSettingsList();
    };
  });
}

async function openSettings() {
  try {
    S.settings = await api('/api/settings');
    $('#cfg-prompt').value = S.settings.system_prompt || '';
    $('#cfg-auto').checked = !!S.settings.auto_approve;
    $('#cfg-connect-timeout').value = S.settings.connect_timeout_secs ?? 30;
    $('#cfg-idle-timeout').value = S.settings.stream_idle_timeout_secs ?? 90;
    $('#cfg-retry-attempts').value = S.settings.retry_max_attempts ?? 3;
    $('#cfg-retry-interval').value = S.settings.retry_interval_secs ?? 5;
    renderSettingsList();
    $('#cfg-status').textContent =
      `${S.settings.models.length} 个模型 · ${S.settings.workspaces.length} 个工作区`;
    $('#settings').classList.remove('hidden');
  } catch (err) { appendNote(`读取设置失败：${err.message}`, 'error'); }
}

async function saveSettings() {
  if (!S.settings) return;
  const patch = {
    models: (S.settings.models || []).map((m) => ({
      id: m.id, name: m.name, provider: m.provider, model_id: m.model_id || '',
      base_url: m.base_url || '', api_key: m.api_key || '',
      enabled: m.enabled !== false, sort_order: m.sort_order || 0,
      created_at: m.created_at || 0,
    })),
    workspaces: (S.settings.workspaces || []).map((w) => ({
      id: w.id, name: w.name, path: w.path, created_at: w.created_at || 0,
      last_used_at: w.last_used_at || 0,
    })),
    active_model_id: S.settings.active_model_id,
    active_workspace_id: S.settings.active_workspace_id,
    system_prompt: $('#cfg-prompt').value,
    auto_approve: $('#cfg-auto').checked,
    connect_timeout_secs: Number($('#cfg-connect-timeout').value) || 30,
    stream_idle_timeout_secs: Number($('#cfg-idle-timeout').value) || 90,
    retry_max_attempts: Number($('#cfg-retry-attempts').value),
    retry_interval_secs: Number($('#cfg-retry-interval').value) || 5,
  };
  try {
    await api('/api/settings', { method: 'PUT', body: JSON.stringify(patch) });
    $('#settings').classList.add('hidden');
    await loadConfig();
    await loadSessions();
    await loadTree();
    await loadCapabilities();
    appendNote('配置已保存，下一次提问起生效');
  } catch (err) {
    $('#cfg-status').textContent = `保存失败：${err.message}`;
  }
}

function bindUI() {
  $('#new-session').onclick = async () => {
    const meta = await createSession();
    selectSession(meta.id);
  };
  $('#session-title').ondblclick = () => {
    const meta = S.sessions.find((s) => s.id === S.currentId);
    const el = $$('.session-item').find((node) => node.dataset.id === S.currentId);
    if (meta && el) startRename(el, meta);
  };
  $('#refresh-tree').onclick = loadTree;
  $('#add-model').onclick = () => {
    if (!S.settings) return;
    const id = `m-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
    S.settings.models.push({
      id, name: '新模型', provider: 'openai', model_id: '', base_url: '',
      api_key: '', api_key_set: false, api_key_masked: '', enabled: true,
      sort_order: S.settings.models.length, created_at: 0,
    });
    renderSettingsList();
  };
  $('#add-workspace').onclick = () => {
    if (!S.settings) return;
    const id = `w-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
    S.settings.workspaces.push({
      id, name: '新工作区', path: '', created_at: 0, last_used_at: 0,
    });
    renderSettingsList();
  };
  $('#btn-send').onclick = sendPrompt;
  $('#btn-cancel').onclick = cancelRun;
  $('#btn-settings').onclick = openSettings;
  $('#btn-close-settings').onclick = () => $('#settings').classList.add('hidden');
  $('#btn-save-settings').onclick = saveSettings;
  $('#settings').onclick = (e) => { if (e.target.id === 'settings') $('#settings').classList.add('hidden'); };
  $('#prompt').onkeydown = (e) => {
    if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendPrompt(); }
  };
  $$('.tab').forEach((btn) => { btn.onclick = () => switchTab(btn.dataset.tab); });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') $('#settings').classList.add('hidden');
  });
}

async function init() {
  bindUI();
  bindSuggestions();
  try {
    await loadConfig();
    await loadSessions();
    if (!S.sessions.length) await createSession();
    selectSession(S.sessions[0].id);
    await loadTree();
    await loadCapabilities();
  } catch (err) {
    $('#composer-hint').textContent = `初始化失败：${err.message}`;
    console.error(err);
  }
}

init();
