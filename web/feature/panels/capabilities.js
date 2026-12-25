'use strict';

/* panels/capabilities — .agents report: builtin tools, MCP server cards
   (expanded on demand) and skills. */

// ── capabilities (.agents/skills + .agents/mcp.json) ──────────────────────
// MCP server cards expand on demand: expanding POSTs /api/agents/mcp-tools,
// which is allowed to connect because the user clicked for it. Expansion
// state lives in S.mcpExpanded / S.mcpTools so a re-render keeps it open.
// Read-only rows of the built-in tool set, including the approval flag, so the
// panel answers "what will need a click" without opening a session.
function builtinToolRows(tools) {
  if (!tools.length) return '<div class="pane-empty">未发现内置工具</div>';
  return tools.map((t) => `
    <div class="cap-tool">
      <div class="cap-tool-head">
        <code>${esc(t.name)}</code>
        ${t.approval ? '<span class="cap-approve">需审批</span>' : '<span class="cap-safe">自动</span>'}
      </div>
      <div class="cap-desc">${esc(t.description || '')}</div>
    </div>`).join('');
}

/// Status line for an MCP card. Two independent facts are deliberately kept
/// apart: what the current session's cached Agent connected at build time
/// (authoritative for tool calls) and what an on-demand probe found when the
/// card was expanded. Before either exists, say so instead of guessing —
/// the static report has no connection state of its own.
function mcpStatusLine(s) {
  if (s.disabled) return { text: '已禁用，不参与构建', err: false };
  const build = S.buildServers.get(s.name);
  let main = '尚未连接（展开会现场连一次）';
  let err = false;
  if (build) {
    if (build.status === 'ok') {
      main = `构建时联通 · ${build.tools || 0} 个工具`;
    } else if (build.status === 'error') {
      main = `构建时连接失败${build.error ? `：${build.error}` : ''}`;
      err = true;
    } else {
      main = `构建状态：${build.status || '未知'}`;
    }
  }
  const probe = S.mcpTools.get(s.name);
  let note = '';
  // Show when the probe ran: the result is cached in the browser, so a stale
  // failure (server was down at that moment) must not look like a live one.
  const at = probe && probe.at ? ` · ${fmtTime(probe.at)}` : '';
  if (probe && probe.state === 'ok') note = `现场探测 · ${probe.tools.length} 个工具${at}`;
  if (probe && probe.state === 'error') { note = `现场探测 · 连接失败${at}`; err = true; }
  return { text: note ? `${main} · ${note}` : main, err };
}

/// Where this MCP definition actually came from. Skills render their SKILL.md
/// path; MCP cards must do the same, otherwise `USER` / `workspace` tags alone
/// don't tell an admin which mcp.json (or which DB) to edit.
function mcpSourcePath(s, roots) {
  const source = s.source || '';
  if (source === 'ws-db') return '<工作区>/.rcode/workspace.sqlite · mcp 表';
  if (source === 'managed') return '<用户目录>/.rcode/config.sqlite · mcp 表';
  const root = (roots || []).find((r) => r.kind === source);
  if (!root) return '';
  return `${String(root.path).replace(/[\\/]+$/, '')}/.agents/mcp.json`;
}

// One card per MCP server. Expanding is a user action because it connects to the
// server; the body renders the cached probe state so a re-render never dials out
// again.
function mcpServerCard(s, roots) {
  const open = S.mcpExpanded.has(s.name);
  const cache = S.mcpTools.get(s.name);
  const status = mcpStatusLine(s);
  const sourcePath = mcpSourcePath(s, roots);
  const cap = managedCap('mcp', s.name);
  let body = '';
  if (open) {
    if (!cache || cache.state === 'loading') {
      body = '<div class="mcp-hint">正在连接并列出工具…</div>';
    } else if (cache.state === 'error') {
      body = `<div class="mcp-hint err">连接失败：${esc(cache.error)}</div>`;
    } else if (!cache.tools.length) {
      body = '<div class="mcp-hint">该服务没有提供工具</div>';
    } else {
      body = cache.tools.map((t) => `
        <div class="cap-tool">
          <div class="cap-tool-head"><code>${esc(t.name)}</code></div>
          <div class="cap-desc">${esc(t.description || '')}</div>
          <code class="mcp-exposed">调用名：${esc(t.exposed)}</code>
        </div>`).join('');
    }
  }
  return `
    <div class="cap-card cap-server${open ? ' open' : ''}" data-server="${esc(s.name)}">
      <div class="cap-head">
        <span class="cap-caret">${open ? '▾' : '▸'}</span>
        <strong>${esc(s.name)}</strong>
        <span class="cap-tag">${esc(s.transport)} · ${esc(sourceLabel(s.source))}</span>
        ${s.disabled ? '<span class="cap-off">已禁用</span>' : ''}
      </div>
      <div class="cap-desc${status.err ? ' err' : ''}">${esc(status.text)}</div>
      ${sourcePath ? `<code class="cap-src">${esc(sourcePath)}</code>` : ''}
      ${capVersionActions('mcp', cap, s.name)}
      ${open ? `<div class="mcp-tools">${body}</div>` : ''}
    </div>`;
}

// ── workspace-scoped capabilities (admin only) ────────────────────────────
// No separate narrow list: each skill / MCP card carries its own
// "转入版本管理" action. Clicking it copies that single item into
// <workspace>/.rcode/workspace.sqlite with a v1 snapshot; the card then shows
// 工作区数据库 + version and offers 版本 / 禁用 actions.
// Workspace-scoped capability management is admin-only. The typeof guard matters:
// card builders run before core.js has finished loading on a cold page.
function isWsAdmin() { return typeof isAdmin === 'function' && isAdmin(); }

// Look up the workspace-managed twin of a discovered skill / MCP by name; null
// means "not imported yet", which the card turns into the import action.
function managedCap(kind, name) {
  if (!isWsAdmin()) return null;
  return (((S.workspaceCaps || {})[kind]) || []).find((x) => x.name === name) || null;
}

function sourceLabel(source) {
  if (source === 'ws-db') return '工作区数据库';
  if (source === 'managed') return '全局托管库';
  if (source === 'user') return '用户目录';
  if (source === 'workspace') return '工作区';
  return source || '';
}

// Either the managed actions (version / toggle / delete) or the import button,
// decided only by whether the item already sits in workspace.sqlite.
function capVersionActions(kind, cap, name, path) {
  if (!isWsAdmin()) return '';
  if (cap) {
    return `
      <div class="cap-actions">
        <span class="cap-managed">工作区数据库 · v${cap.active_version || 1}</span>
        <button class="btn ghost small" data-ws-version-id="${kind}" data-id="${esc(cap.id)}">版本</button>
        <button class="btn ghost small" data-ws-toggle="${kind}" data-id="${esc(cap.id)}">${cap.enabled ? '禁用' : '启用'}</button>
        <button class="btn ghost small danger" data-ws-delete="${kind}" data-id="${esc(cap.id)}">删除</button>
      </div>`;
  }
  return `
    <div class="cap-actions">
      <button class="btn ghost small" data-ws-add="${kind}" data-name="${esc(name)}"${path ? ` data-path="${esc(path)}"` : ''}>转入版本管理</button>
    </div>`;
}

// Banner above the lists: counts what is already managed and offers the bulk
// import; per-item import lives on each card.
function workspaceCapBar() {
  if (!isWsAdmin()) return '';
  const caps = S.workspaceCaps || { mcp: [], skills: [] };
  return `
    <div class="cap-ws-bar">
      <span>工作区版本管理 · 已纳管 ${caps.mcp.length + caps.skills.length} 项（点卡片上的「转入版本管理」逐项纳入）</span>
      <button class="btn ghost small" id="ws-import-mcp">导入全部 mcp.json</button>
      <button class="btn ghost small" id="ws-import-skills">导入全部 skills</button>
    </div>`;
}

// Import one discovered item into the workspace DB. The cached build/probe state
// no longer describes the DB-backed definition, so it is dropped before reload.
async function importOneWorkspaceCap(kind, name, path) {
  try {
    const data = await api('/api/capabilities/workspace/import-one', {
      method: 'POST',
      body: JSON.stringify({ kind, name, path: path || null }),
    });
    appendNote(data.already_managed
      ? `「${name}」已在版本管理中`
      : `「${name}」已转入工作区数据库版本管理`);
    // The previous Agent build's connection state no longer applies to the
    // DB-backed definition; don't show a stale "disabled" line.
    S.buildServers.delete(name);
    await loadCapabilities();
  } catch (err) {
    appendNote(`转入版本管理失败：${err.message}`, 'error');
  }
}

function openWorkspaceVersion(kind, id) {
  const idx = (((S.workspaceCaps || {})[kind]) || []).findIndex((x) => x.id === id);
  if (idx >= 0) openVersionPanel(kind, idx, 'workspace');
}

// Failure is not fatal: an empty map simply renders the import actions instead
// of the managed ones, so the capabilities pane stays usable.
async function loadWorkspaceCapabilities() {
  if (typeof isAdmin !== 'function' || !isAdmin()) {
    S.workspaceCaps = { mcp: [], skills: [] };
    return;
  }
  try {
    const [mcp, skills] = await Promise.all([
      api('/api/capabilities/workspace/mcp'),
      api('/api/capabilities/workspace/skills'),
    ]);
    S.workspaceCaps = { mcp: mcp.items || [], skills: skills.items || [] };
  } catch (err) {
    S.workspaceCaps = { mcp: [], skills: [] };
  }
}

// Bulk import from .agents. Per-item errors are logged rather than alerted: a
// half-broken directory should still import its healthy items.
async function importWorkspaceCaps(kind) {
  try {
    const data = await api('/api/capabilities/workspace/import', {
      method: 'POST',
      body: JSON.stringify({ kind }),
    });
    const label = kind === 'mcp' ? 'MCP' : '技能';
    appendNote(`工作区${label}导入完成：新增 ${data.added || 0}，跳过 ${data.skipped || 0}`);
    if (data.errors && data.errors.length) console.warn('[workspace capability import]', data.errors);
    await loadCapabilities();
  } catch (err) {
    appendNote(`导入工作区能力失败：${err.message}`, 'error');
  }
}

async function toggleWorkspaceCap(kind, id) {
  const item = ((S.workspaceCaps || {})[kind] || []).find((x) => x.id === id);
  if (!item) return;
  try {
    await api('/api/capabilities/workspace/toggle', {
      method: 'POST',
      body: JSON.stringify({ kind, id, enabled: !item.enabled }),
    });
    S.buildServers.delete(item.name);
    await loadCapabilities();
  } catch (err) {
    appendNote(`切换工作区能力失败：${err.message}`, 'error');
  }
}

async function deleteWorkspaceCap(kind, id) {
  const item = ((S.workspaceCaps || {})[kind] || []).find((x) => x.id === id);
  if (!item) return;
  if (!confirm(`确定删除工作区${kind === 'mcp' ? ' MCP ' : '技能'}「${item.name}」？`)) return;
  try {
    await api(`/api/capabilities/workspace/${kind}/${encodeURIComponent(id)}`, { method: 'DELETE' });
    // Drop cached connection/probe state so the re-rendered card (now back to
    // "转入版本管理" if the source is still in .agents) doesn't show a stale line.
    S.buildServers.delete(item.name);
    S.mcpTools.delete(item.name);
    S.mcpExpanded.delete(item.name);
    await loadCapabilities();
  } catch (err) {
    appendNote(`删除工作区能力失败：${err.message}`, 'error');
  }
}

// One repaint from S.capabilities (+ S.workspaceCaps): sources, build errors,
// built-in tools, skills and MCP cards, then all delegated handlers.
function renderCapabilities() {
  const d = S.capabilities;
  const pane = $('#pane-agents');
  if (!d || !pane) return;
  const builtin = d.builtin_tools || [];
  const skills = d.skills || [];
  const servers = d.mcp_servers || [];
  const errors = d.errors || [];
  const badge = $('#badge-agents');
  if (badge) badge.textContent = skills.filter((s) => !s.disabled).length + servers.filter((s) => !s.disabled).length;

  const roots = (d.roots || []).map((r) => `
    <div class="cap-root">
      <span class="cap-tag">${esc(r.kind)}</span>
      <code>${esc(r.path)}</code>
      <span class="cap-flags">skills ${r.skills ? '✓' : '—'} · mcp.json ${r.mcp ? '✓' : '—'}</span>
    </div>`).join('');
  const skillCards = skills.length ? skills.map((s) => `
    <div class="cap-card">
      <div class="cap-head"><strong>${esc(s.name)}</strong><span class="cap-tag">${esc(sourceLabel(s.source))}</span>${s.disabled ? '<span class="cap-off">已禁用</span>' : ''}</div>
      <div class="cap-desc${s.disabled ? ' disabled-text' : ''}">${esc(s.description || '')}</div>
      <code>${esc(s.path)}</code>
      ${capVersionActions('skills', managedCap('skills', s.name), s.name, s.path)}
    </div>`).join('') : '<div class="pane-empty">未发现技能（skills/&lt;name&gt;/SKILL.md）</div>';
  const serverCards = servers.length ? servers.map((s) => mcpServerCard(s, d.roots)).join('')
    : '<div class="pane-empty">未配置 MCP server</div>';
  const errorBlock = errors.length
    ? `<div class="cap-errors">${errors.map((e) => `<div>· ${esc(e)}</div>`).join('')}</div>` : '';
  // Connection problems from this session's last Agent build. The transcript
  // note points here, so they must actually be listed; a stale report (from
  // before an mcp.json edit) is fine as long as it is labelled as such.
  const buildBlock = (S.buildErrors || []).length
    ? `<div class="cap-errors"><div>本会话上次构建${S.buildAt ? `（${esc(fmtTime(S.buildAt))}）` : ''}的连接提示：</div>${S.buildErrors.map((e) => `<div>· ${esc(e)}</div>`).join('')}</div>`
    : '';

  const agentsMdLine = d.agents_md_bytes > 0
    ? `<div class="cap-root"><span class="cap-tag">project</span><code>AGENTS.md</code><span class="cap-flags">已注入系统提示词 · ${(d.agents_md_bytes / 1024).toFixed(1)} KiB</span></div>`
    : `<div class="cap-root"><span class="cap-tag">project</span><code>AGENTS.md</code><span class="cap-flags">未找到（工作区根目录无此文件）</span></div>`;

  pane.innerHTML = `
    <div class="cap-bar">
      <div class="pane-title">能力来源 · ${esc(d.workspace || '')}</div>
      <button id="btn-reload-agents" class="btn ghost small">⟳ 重新加载</button>
    </div>
    ${workspaceCapBar()}
    <div class="cap-roots">${roots}</div>
    ${agentsMdLine}
    ${errorBlock}
    ${buildBlock}
    <div class="pane-title">内置工具 · ${builtin.length}</div>${builtinToolRows(builtin)}
    <div class="pane-title">技能 · ${skills.length}</div>${skillCards}
    <div class="pane-title">MCP 服务 · ${servers.length}</div>${serverCards}
    <div class="cap-foot">技能由 <code>load_skill</code> 按需读取；MCP 工具名带 <code>mcp_</code> 前缀，调用前会弹出审批卡片。点击 MCP 服务行可展开查看其工具列表（会实际连接一次）。</div>`;
  const btn = $('#btn-reload-agents');
  if (btn) btn.onclick = reloadCapabilities;
  pane.querySelectorAll('.cap-server').forEach((el) => {
    const head = el.querySelector('.cap-head');
    if (head) head.onclick = () => toggleMcpServer(el.dataset.server);
  });
  const impMcp = $('#ws-import-mcp');
  if (impMcp) impMcp.onclick = () => importWorkspaceCaps('mcp');
  const impSkills = $('#ws-import-skills');
  if (impSkills) impSkills.onclick = () => importWorkspaceCaps('skills');
  pane.querySelectorAll('[data-ws-toggle]').forEach((el) => {
    el.onclick = (e) => { e.stopPropagation(); toggleWorkspaceCap(el.dataset.wsToggle, el.dataset.id); };
  });
  pane.querySelectorAll('[data-ws-delete]').forEach((el) => {
    el.onclick = (e) => { e.stopPropagation(); deleteWorkspaceCap(el.dataset.wsDelete, el.dataset.id); };
  });
  pane.querySelectorAll('[data-ws-add]').forEach((el) => {
    el.onclick = (e) => {
      e.stopPropagation();
      importOneWorkspaceCap(el.dataset.wsAdd, el.dataset.name, el.dataset.path);
    };
  });
  pane.querySelectorAll('[data-ws-version-id]').forEach((el) => {
    el.onclick = (e) => { e.stopPropagation(); openWorkspaceVersion(el.dataset.wsVersionId, el.dataset.id); };
  });
}

// Expanding connects once (the click is the consent) and caches the probe in
// S.mcpTools, so collapsing and re-expanding costs no extra connection.
async function toggleMcpServer(name) {
  if (!name) return;
  if (S.mcpExpanded.has(name)) {
    S.mcpExpanded.delete(name);
    renderCapabilities();
    return;
  }
  S.mcpExpanded.add(name);
  S.mcpTools.set(name, { state: 'loading' });
  renderCapabilities();
  try {
    const data = await api('/api/agents/mcp-tools', {
      method: 'POST',
      body: JSON.stringify({ name }),
    });
    S.mcpTools.set(name, { state: 'ok', tools: data.tools || [], at: Date.now() });
  } catch (err) {
    S.mcpTools.set(name, { state: 'error', error: err.message, at: Date.now() });
  }
  renderCapabilities();
}

// Fetch the static report plus workspace state, render once, then probe every
// enabled MCP server in parallel and repaint with the live status.
async function loadCapabilities() {
  try {
    const [data] = await Promise.all([api('/api/agents'), loadWorkspaceCapabilities()]);
    S.capabilities = data;
    renderCapabilities();
    // 方案 B：打开面板时自动对每个已启用的 MCP 服务做一次现场探测，
    // 没连上的服务直接以红色错误显示在卡片状态行（复用 mcpStatusLine 已有的 error 渲染）。
    // 探测结果缓存进 S.mcpTools，不会重复发请求。
    const servers = (data.mcp_servers || []).filter((s) => !s.disabled);
    await Promise.all(servers.map(async (s) => {
      try {
        const probe = await api('/api/agents/mcp-tools', {
          method: 'POST',
          body: JSON.stringify({ name: s.name }),
        });
        S.mcpTools.set(s.name, { state: 'ok', tools: probe.tools || [], at: Date.now() });
      } catch (err) {
        S.mcpTools.set(s.name, { state: 'error', error: err.message, at: Date.now() });
      }
    }));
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
