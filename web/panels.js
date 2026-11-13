'use strict';

/* panels — right-hand inspector panes: tool timeline, change records,
   workspace file tree (lazy per-directory expansion, rendered into both the
   sidebar and the files pane) and the .agents capabilities report. */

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
// The server returns one directory level per request. `treeExpanded` holds the
// open directory paths (empty on load / refresh / workspace switch), and both
// the sidebar tree and the files pane render from the same state.
function treeRows(items, depth) {
  return items.map((i) => {
    const isDir = !!i.dir;
    const expanded = isDir && S.treeExpanded.has(i.path);
    const loading = isDir && S.treeLoading.has(i.path);
    const glyph = isDir ? (loading ? '&#8943;' : expanded ? '&#9662;' : '&#9656;') : '&#183;';
    const cls = `tree-row${isDir ? ' dir' : ''}${expanded ? ' open' : ''}${S.selectedFile === i.path ? ' selected' : ''}`;
    let html = `
    <div class="${cls}" data-path="${esc(i.path)}" data-dir="${isDir ? '1' : ''}"${isDir ? '' : ' draggable="true"'} style="padding-left:${6 + depth * 12}px">
      <span class="t-glyph">${glyph}</span><span>${esc(i.name)}</span>
    </div>`;
    if (expanded) {
      const hintStyle = `padding-left:${6 + (depth + 1) * 12}px`;
      if (loading) {
        html += `<div class="tree-hint" style="${hintStyle}">加载中…</div>`;
      } else {
        const kids = S.treeChildren.get(i.path) || [];
        html += kids.length ? treeRows(kids, depth + 1)
          : `<div class="tree-hint" style="${hintStyle}">（空目录）</div>`;
      }
    }
    return html;
  }).join('');
}

function renderTree() {
  const html = treeRows(S.tree, 0) || '<div class="pane-empty">工作区为空</div>';
  const side = $('#side-tree');
  const pane = $('#pane-tree');
  if (side) side.innerHTML = html;
  if (pane) pane.innerHTML = html;
}

async function toggleTreeDir(path) {
  if (S.treeExpanded.has(path)) {
    S.treeExpanded.delete(path);
    renderTree();
    return;
  }
  S.treeExpanded.add(path);
  renderTree();
  if (S.treeChildren.has(path) || S.treeLoading.has(path)) return;
  S.treeLoading.add(path);
  renderTree();
  try {
    const data = await api(`/api/workspace/tree?path=${encodeURIComponent(path)}`);
    S.treeChildren.set(path, data.items || []);
  } catch (err) {
    S.treeChildren.set(path, []);
    appendNote(`展开目录失败：${err.message}`, 'error');
  } finally {
    S.treeLoading.delete(path);
    renderTree();
  }
}

async function loadTree() {
  try {
    const data = await api('/api/workspace/tree');
    S.tree = data.items || [];
    S.treeRoot = data.root || '';
    S.treeChildren.clear();
    S.treeExpanded.clear();
    S.treeLoading.clear();
    S.selectedFile = null;
    const pane = $('#pane-files');
    if (pane) pane.innerHTML = `<div class="pane-title">${esc(S.treeRoot)}</div>
      <div id="pane-tree"></div>
      <div class="file-preview" id="file-preview"><div class="fp-path">点击任意文件预览内容</div></div>`;
    renderTree();
  } catch (err) {
    const msg = `<div class="pane-empty">${esc(err.message)}</div>`;
    const side = $('#side-tree');
    const pane = $('#pane-tree');
    if (side) side.innerHTML = msg;
    if (pane) pane.innerHTML = msg;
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
// MCP server cards expand on demand: expanding POSTs /api/agents/mcp-tools,
// which is allowed to connect because the user clicked for it. Expansion
// state lives in S.mcpExpanded / S.mcpTools so a re-render keeps it open.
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

function mcpServerCard(s) {
  const open = S.mcpExpanded.has(s.name);
  const cache = S.mcpTools.get(s.name);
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
        <span class="cap-tag">${esc(s.transport)} · ${esc(s.source)}</span>
        ${s.disabled ? '<span class="cap-off">已禁用</span>' : ''}
      </div>
      <div class="cap-desc">${esc(s.status || '待首次提问连接')}${s.error ? ` · ${esc(s.error)}` : ''}</div>
      ${open ? `<div class="mcp-tools">${body}</div>` : ''}
    </div>`;
}

function renderCapabilities() {
  const d = S.capabilities;
  const pane = $('#pane-agents');
  if (!d || !pane) return;
  const builtin = d.builtin_tools || [];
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
  const serverCards = servers.length ? servers.map(mcpServerCard).join('')
    : '<div class="pane-empty">未配置 MCP server</div>';
  const errorBlock = errors.length
    ? `<div class="cap-errors">${errors.map((e) => `<div>· ${esc(e)}</div>`).join('')}</div>` : '';

  pane.innerHTML = `
    <div class="cap-bar">
      <div class="pane-title">能力来源 · ${esc(d.workspace || '')}</div>
      <button id="btn-reload-agents" class="btn ghost small">⟳ 重新加载</button>
    </div>
    <div class="cap-roots">${roots}</div>
    ${errorBlock}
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
}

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
    S.mcpTools.set(name, { state: 'ok', tools: data.tools || [] });
  } catch (err) {
    S.mcpTools.set(name, { state: 'error', error: err.message });
  }
  renderCapabilities();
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
