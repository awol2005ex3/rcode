'use strict';

/* sessions — config selects (model / role), session list CRUD + selection,
   prompt/cancel, and transcript export. Session selection re-binds the SSE
   stream and replays the event log; cross-workspace selection activates that
   workspace. */

// Line icons for the session list (WorkBuddy-style, driven by .ico CSS).
// Six-spoke teal spinner, matching WorkBuddy's running-session indicator.
const RUN_ICON = '<svg class="ico-run" viewBox="0 0 24 24" aria-hidden="true">' +
  '<g stroke="currentColor" stroke-width="2.6" stroke-linecap="round">' +
  '<path d="M12 4.5v3"/><path d="M12 16.5v3" opacity=".45"/>' +
  '<path d="M4.5 12h3" opacity=".7"/><path d="M16.5 12h3"/>' +
  '<path d="M6.7 6.7l2.1 2.1" opacity=".55"/><path d="M15.2 15.2l2.1 2.1"/>' +
  '<path d="M17.3 6.7l-2.1 2.1" opacity=".7"/><path d="M8.8 15.2l-2.1 2.1" opacity=".45"/>' +
  '</g></svg>';
const RENAME_ICON = '<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M12 20h9"/><path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4z"/></svg>';
const FORK_ICON = '<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><circle cx="6" cy="5" r="2"/><circle cx="18" cy="12" r="2"/><circle cx="6" cy="19" r="2"/><path d="M6 7v10M8 5h5a5 5 0 0 1 5 5"/></svg>';
const DELETE_ICON = '<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M4 7h16M10 11v6M14 11v6M6 7l1 13h10l1-13M9 7V4h6v3"/></svg>';
const FILE_ICON = '<svg class="ico-file" viewBox="0 0 24 24" aria-hidden="true"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><path d="M14 2v6h6"/></svg>';
const FOLDER_ICON = '<svg class="ico-folder" viewBox="0 0 24 24" aria-hidden="true"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/></svg>';

// Relative time for the session list, WorkBuddy style: "刚刚 / N分钟前 /
// N小时前 / N天前 / M月D日". Kept local so panels/timeline.js keeps its exact HH:MM.
function fmtRelative(ts) {
  const t = Number(ts);
  if (!t) return '';
  const diff = Date.now() - t;
  if (diff < 60_000) return '刚刚';
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)}分钟前`;
  if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)}小时前`;
  if (diff < 7 * 86_400_000) return `${Math.floor(diff / 86_400_000)}天前`;
  const d = new Date(t);
  return `${d.getMonth() + 1}月${d.getDate()}日`;
}

async function loadConfig() {
  S.config = await api('/api/config');
  const c = S.config;
  $('#mode-label').textContent = c.provider === 'faux' ? 'faux · 离线演示' : 'openai · 真实模型';
  $('#mode-dot').className = `dot ${c.provider === 'faux' ? '' : 'live'}`;
  // Apply site title from config to the browser tab. (The in-app topbar
  // heading #session-title shows the current session's title, managed by
  // sessions.js, so it is not touched here.)
  const title = (c.site_title || 'rcode').trim() || 'rcode';
  document.title = title;
  // Apply site icon to the sidebar brand mark: an image (data URL) or a glyph.
  const markEl = $('.brand-mark');
  if (markEl && c.site_icon) {
    if (c.site_icon.startsWith('data:')) {
      markEl.textContent = '';
      markEl.style.backgroundImage = `url(${c.site_icon})`;
      markEl.style.backgroundSize = 'cover';
    } else {
      markEl.textContent = c.site_icon;
      markEl.style.backgroundImage = '';
    }
  }
  renderModelSelect(c);
  renderRoleSelect(c);
}

// Topbar model switcher: mirrors the old chip text (`provider · model_id`),
// with the profile name as a hover tooltip for telling duplicates apart.
function renderModelSelect(c) {
  const sel = $('#model-select');
  if (!sel) return;
  const models = c.models || [];
  const active = c.active_model_id || '';
  sel.innerHTML = models
    .map((m) => {
      const label = m.provider === 'faux'
        ? 'faux · 离线演示'
        : `${m.provider} · ${m.model_id || m.name || '—'}`;
      return `<option value="${esc(m.id)}" title="${esc(m.name || '')}" ${m.id === active ? 'selected' : ''}>${esc(label)}</option>`;
    })
    .join('');
  // Model switching is a global admin action. A CAS user runs on the default
  // model configured in Settings → 登录, so keep the select visible but read-only.
  const admin = isAdmin();
  sel.disabled = !models.length || !admin;
  sel.title = admin ? '切换模型（下一次提问生效）' : '模型由管理员设置，当前使用你的默认模型';
}

function renderRoleSelect(c) {
  const sel = $('#role-select');
  if (!sel) return;
  const roles = c.roles || [];
  const active = c.active_role_id || '';
  sel.innerHTML = roles
    .map((r) => `<option value="${esc(r.id)}" title="${esc(r.description || '')}" ${r.id === active ? 'selected' : ''}>${esc(r.name)}</option>`)
    .join('');
  // Same policy as the model switcher: regular users get the admin-assigned
  // role prompt and cannot change it from the topbar.
  sel.disabled = !roles.length || !isAdmin();
  sel.title = isAdmin() ? '切换角色（系统提示词预设）' : '角色由管理员设置，当前使用你的默认角色';
}

async function loadSessions() {
  const data = await api('/api/sessions');
  S.groups = data.groups || [];
  S.sessions = S.groups.flatMap((g) => g.sessions || []);
  S.activeWorkspaceId = data.active_workspace_id || '';
  renderSessions();
}

// The session to reopen on boot: the latest session belonging to the active
// (most-recently-used) workspace, not the globally newest one. Keeps a refresh
// from yanking the user to whichever workspace happens to hold the newest
// session. Falls back to the active group's empty marker (null) so the caller
// can create a session there instead.
function activeSessionId() {
  const wsId = S.activeWorkspaceId;
  const group = S.groups.find((g) => g.id === wsId);
  if (group && (group.sessions || []).length) return group.sessions[0].id;
  // Active workspace has no sessions yet — fall back to the newest session
  // only if no workspace is marked active at all (e.g. legacy/empty config).
  if (!wsId && S.sessions.length) return S.sessions[0].id;
  return null;
}

function sessionItemHtml(s) {
  return `
    <div class="session-item ${s.id === S.currentId ? 'active' : ''}" data-id="${esc(s.id)}">
      <span class="s-icon">${s.running ? RUN_ICON : FILE_ICON}</span>
      <span class="s-title">${esc(s.title)}</span>
      <span class="s-time">${fmtRelative(s.created_at)}</span>
      <span class="s-actions">
        <button class="s-act" data-act="fork" title="从该会话派生分支">${FORK_ICON}</button>
        <button class="s-act" data-act="rename" title="重命名">${RENAME_ICON}</button>
        <button class="s-act delete" data-act="delete" title="删除会话">${DELETE_ICON}</button>
      </span>
    </div>`;
}

// Single source of truth for the sidebar runner dots. Called on every status
// flip (send / status events / replay_end) and by loadSessions(); cheap no-op
// when nothing changed, so frequent status events don't re-render the list.
function syncSessionRunning(id, running) {
  const meta = S.sessions.find((s) => s.id === id);
  if (!meta || !!meta.running === !!running) return;
  meta.running = !!running;
  const el = $$('.session-item').find((node) => node.dataset.id === id);
  if (!el) { renderSessions(); return; }
  const icon = el.querySelector('.s-icon');
  if (icon) icon.innerHTML = running ? RUN_ICON : FILE_ICON;
}

// Populate the topbar ACP switcher from the admin-configured profiles. The
// activation endpoint only accepts an existing profile id, so regular users
// can never point the takeover at an arbitrary binary.
function renderAcpSelect(acp, active) {
  const sel = $('#acp-select');
  if (!sel) return;
  const agents = acp?.agents || [];
  const ready = !!(S.settings?.acp_enabled && agents.length);
  sel.innerHTML = '';
  agents.forEach((a) => {
    const opt = document.createElement('option');
    opt.value = a.id;
    opt.textContent = a.name || a.command || a.id;
    sel.appendChild(opt);
  });
  if (active) sel.value = active.id;
  sel.disabled = !ready || !isAdmin();
  sel.title = ready
    ? '切换外部 ACP agent（下一次接管生效）'
    : 'ACP 接管未启用：请在设置中打开开关并配置 agent';
  if (!sel.dataset.acpWired) {
    sel.dataset.acpWired = '1';
    sel.onchange = async () => {
      const id = sel.value;
      try {
        await api('/api/config', { method: 'PUT', body: JSON.stringify({ acp_active_agent: id }) });
        if (S.settings?.acp_config) S.settings.acp_config.active_agent = id;
        renderSessions();
        appendNote('已切换 ACP agent，下一次接管生效');
      } catch (err) {
        appendNote(`切换 ACP agent 失败：${err.message}`, 'error');
        renderSessions();
      }
    };
  }
}

function renderSessions() {
  const list = $('#session-list');
  const current = S.sessions.find((s) => s.id === S.currentId);
  if (current) $('#session-title').textContent = current.title;
  $('#btn-export').disabled = !current;
  // The takeover button only makes sense with a session and a configured
  // external agent; the server rejects the call otherwise.
  const acp = S.settings?.acp_config;
  const active = (acp?.agents || []).find((a) => a.id === acp.active_agent) || acp?.agents?.[0];
  renderAcpSelect(acp, active);
  const acpBtn = $('#btn-acp');
  if (acpBtn) {
    const acpReady = !!(S.settings && S.settings.acp_enabled && active && (active.command || '').trim());
    acpBtn.disabled = !current || !acpReady;
    acpBtn.title = acpReady
      ? `把当前任务交给「${active.name || active.command}」接管；过程记入本会话时间线，结论并入本会话上下文`
      : 'ACP 接管未启用：请在设置中打开开关并填写启动命令';
  }
  if (!S.groups.length) {
    list.innerHTML = '<div class="pane-empty">暂无工作区，请在设置中添加</div>';
    return;
  }
  list.innerHTML = S.groups.map((g) => `
    <div class="session-group">
      <div class="group-head ${g.active ? 'active' : ''}" title="${esc(g.path)}">
        ${FOLDER_ICON}<span class="g-name">${esc(g.name)}</span>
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
        if (btn.dataset.act === 'fork') forkSession(meta);
        else if (btn.dataset.act === 'rename') startRename(el, meta);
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

// Fork a session into an independent copy. `atSeq` is an agent_end event seq —
// the END of a completed turn — so the child inherits through that answer and
// the next input is a genuinely new question. Omitting it uses the latest
// completed turn. On success, refresh the sidebar and open the child.
async function forkSession(meta, atSeq) {
  try {
    const body = atSeq ? { at_seq: Number(atSeq) } : {};
    const child = await api(`/api/sessions/${encodeURIComponent(meta.id)}/fork`, {
      method: 'POST', body: JSON.stringify(body),
    });
    await loadSessions();
    await selectSession(child.id);
    appendNote(`已从「${meta.title}」派生新会话：${child.title}`);
  } catch (err) {
    appendNote(`派生失败：${err.message}`, 'error');
  }
}

async function selectSession(id) {
  let meta = S.sessions.find((s) => s.id === id);
  if (!meta) return;
  // Selecting a session from another workspace also makes that workspace
  // active, so the file tree and new sessions follow the conversation.
  // Regular users are pinned to their own workspace — never call the admin-only
  // activate endpoint for them (it would 403 and could point them elsewhere).
  if (isAdmin() && meta.workspace_id && meta.workspace_id !== S.activeWorkspaceId) {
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
  S.todos = []; S.todoCard = null; S.questions = new Map();
  renderTodosPane();
  S.trace = []; S.traceIndex = new Map(); S.thinkingEntry = null; S.thinkingCard = null;
  S.acpEventSeq = 0;
  S.acpMsgKey = null; S.acpMsgText = '';
  S.acpThKey = null; S.acpThText = '';
  S.traceModel = '';
  S.traceRendered = 0;
  S.buildServers = new Map(); S.buildErrors = []; S.buildAt = 0;
  S.contextStats = null;
  S.streaming = null; S.domCounter = 0; S.selectedFile = null;
  S.replaying = true;
  resetTranscript();
  setReplaying(true);
  $('#session-title').textContent = meta.title;
  renderSessions();
  // No renderTimeline()/renderChanges() here: S.trace and S.diffs were just
  // cleared, so both would paint empty panes for a pane that is usually hidden
  // anyway. switchTab() re-renders on show, and the replay below appends rows
  // incrementally (see renderTimeline's S.traceRendered fast path).
  setState('idle', '空闲');
  $('#composer-hint').textContent = '回放事件流中…';
  connect(id);
}

// ── actions ────────────────────────────────────────────────────────────────
// Stage picked image files for the next prompt. Reads each as raw base64 so the
// JSON payload can embed it directly (server strips the data: prefix itself).
function stageImages(files) {
  const list = Array.from(files || []).filter((f) => f.type.startsWith('image/'));
  if (!list.length) return;
  list.forEach((file) => {
    const reader = new FileReader();
    reader.onload = () => {
      const result = String(reader.result || '');
      const comma = result.indexOf(',');
      const data = comma >= 0 ? result.slice(comma + 1) : result;
      S.pendingImages.push({ dataUrl: result, mime: file.type, data });
      renderImagePreview();
    };
    reader.readAsDataURL(file);
  });
}

// Re-render the staged-image strip above the composer.
function renderImagePreview() {
  const box = $('#image-preview');
  if (!box) return;
  const imgs = S.pendingImages || [];
  box.classList.toggle('hidden', !imgs.length);
  box.innerHTML = imgs.map((im, i) => `
    <span class="img-chip">
      <img src="${esc(im.dataUrl)}" alt="附件 ${i + 1}" />
      <button class="img-remove" data-idx="${i}" title="移除图片">×</button>
    </span>`).join('');
  box.querySelectorAll('.img-remove').forEach((btn) => {
    btn.onclick = () => {
      S.pendingImages.splice(Number(btn.dataset.idx), 1);
      renderImagePreview();
    };
  });
}

function bindImageAttach() {
  const btn = $('#btn-attach-image');
  const input = $('#image-upload-input');
  if (!btn || !input) return;
  btn.onclick = () => input.click();
  input.onchange = () => {
    stageImages(input.files);
    input.value = '';
  };
  // Clipboard screenshots (Win+Shift+S / "Copy Image") arrive as file items on
  // the textarea's paste event — a <input type=file> can never receive them.
  // Reuse the same staging path as the picker/drop so previews and payloads stay
  // identical. Deliberately don't preventDefault: if the clipboard also carries
  // text, let the browser paste it normally; an image-only paste is a no-op for
  // a plain textarea anyway.
  const prompt = $('#prompt');
  if (prompt) {
    prompt.addEventListener('paste', (e) => {
      const items = e.clipboardData && e.clipboardData.items;
      if (!items) return;
      const files = [];
      Array.from(items).forEach((item) => {
        if (item.kind !== 'file' || !item.type.startsWith('image/')) return;
        const file = item.getAsFile();
        if (file) files.push(file);
      });
      if (files.length) stageImages(files);
    });
  }
}

async function sendPrompt() {
  const input = $('#prompt');
  const text = input.value.trim();
  const images = (S.pendingImages || []).slice();
  // Allow sending with images but no text (server adds a default caption).
  if ((!text && !images.length) || !S.currentId || S.busy) return;
  input.value = '';
  // Optimistically clear the staged images; restore on failure.
  S.pendingImages = [];
  renderImagePreview();
  try {
    await api(`/api/sessions/${encodeURIComponent(S.currentId)}/prompt`, {
      method: 'POST',
      body: JSON.stringify({ text, images: images.map((im) => ({ data: im.data, mime_type: im.mime })) }),
    });
    // Mark this session as running immediately so the sidebar dot shows before
    // the first status event lands.
    syncSessionRunning(S.currentId, true);
    // Title may have been renamed server-side; refresh the sidebar.
    setTimeout(async () => { try { await loadSessions(); } catch (_) {} }, 400);
  } catch (err) {
    appendNote(`发送失败：${err.message}`, 'error');
    input.value = text;
    S.pendingImages = images;
    renderImagePreview();
  }
}

async function cancelRun() {
  if (!S.currentId) return;
  // Optimistically settle the UI: a run stuck inside a long tool call or MCP
  // request can delay the server's terminal `status idle` event, and until it
  // lands the composer stays disabled ("中断不了"). Flip to idle right away; the
  // server's own status/cancelled events (or a replay after refresh) confirm it.
  setState('idle', '中断中…');
  endThinking();
  traceClose();
  syncSessionRunning(S.currentId, false);
  try {
    await api(`/api/sessions/${encodeURIComponent(S.currentId)}/cancel`, { method: 'POST', body: '{}' });
  } catch (err) {
    appendNote(`中断失败：${err.message}`, 'error');
    setState('idle', '已中断');
  }
}

// Transcript export: the server answers with Content-Disposition attachment,
// so a plain anchor click hands the filename to the browser's download flow.
function exportSession() {
  if (!S.currentId) return;
  const a = document.createElement('a');
  a.href = `/api/sessions/${encodeURIComponent(S.currentId)}/export`;
  a.download = '';
  document.body.appendChild(a);
  a.click();
  a.remove();
  appendNote('已开始导出会话 Markdown');
}

// Hand the current task to an external ACP agent. The takeover runs on the
// server (it owns the child process and the permission round-trips); its
// process shows up in this session's timeline and its conclusion is merged
// into the session context so the built-in agent can carry on afterwards.
async function acpTakeover() {
  if (!S.currentId) return;
  const input = $('#prompt');
  const rawText = input?.value || '';
  const task = rawText.trim();
  const images = (S.pendingImages || []).slice();
  try {
    await api(`/api/sessions/${encodeURIComponent(S.currentId)}/acp/takeover`, {
      method: 'POST',
      body: JSON.stringify({
        task,
        images: images.map((im) => ({ data: im.data, mime_type: im.mime })),
      }),
    });
    // The server echoes the task back as a user_message event; clear the
    // composer (including staged images) only after the takeover was accepted.
    if (input) input.value = '';
    S.pendingImages = [];
    renderImagePreview();
    syncSessionRunning(S.currentId, true);
    const acp = S.settings?.acp_config;
    const active = (acp?.agents || []).find((a) => a.id === acp.active_agent) || acp?.agents?.[0];
    appendNote(`已把任务交给「${active?.name || active?.command || '外部 ACP agent'}」接管`);
  } catch (err) {
    appendNote(`ACP 接管失败：${err.message}`, 'error');
    if (input) input.value = rawText;
    S.pendingImages = images;
    renderImagePreview();
  }
}
