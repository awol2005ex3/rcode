'use strict';

/* settings/capabilities.js — MCP / skills / grants tabs. Data lives in the
   global config.sqlite `mcp` and `skills` tables with a version snapshot on
   every save. Each row opens the shared popup editor; 保存 inside the editor
   POSTs the dedicated endpoint immediately (the footer 保存配置 button is NOT
   used for these tabs, so adding one can't accidentally submit the model list). */

// Each loader refreshes one tab, but S.managed is shared: the grants matrix
// and the popup editor read the same arrays, so they always match the lists.
async function loadManagedMcp() {
  const r = await api('/api/capabilities/mcp');
  S.managed.mcp = r.items || [];
  renderMcpList();
}

async function loadManagedSkills() {
  const r = await api('/api/capabilities/skills');
  S.managed.skills = r.items || [];
  renderSkillList();
}

async function loadGrants() {
  const r = await api('/api/capabilities/grants');
  S.managed.grants = r.grants || [];
  renderGrants();
}

// Rows carry their position as `data-idx`; every handler resolves the item
// through S.managed instead of trusting ids embedded in the DOM.
function renderMcpList() {
  const list = S.managed.mcp || [];
  const el = $('#mcp-list');
  if (!el) return;
  el.innerHTML = list.length ? `
    <table class="settings-table">
      <thead><tr><th>名称</th><th>传输</th><th>目标（URL / 命令）</th><th>版本</th><th>状态</th><th class="st-actions"></th></tr></thead>
      <tbody>${list.map((m, i) => {
        const cfg = m.config || {};
        const target = cfg.url || cfg.command || '—';
        return `<tr class="settings-row ${m.enabled ? '' : 'disabled'}" data-kind="mcp" data-idx="${i}">
          <td>${esc(m.name)}</td>
          <td>${cfg.url ? 'HTTP' : 'stdio'}</td>
          <td class="st-mono st-ellipsis" title="${esc(target)}">${esc(target)}</td>
          <td class="st-mono">v${m.active_version}</td>
          <td>${m.enabled ? '启用' : '禁用'}</td>
          <td class="st-actions">
            <button class="sc-edit" data-act="edit" data-kind="mcp" data-idx="${i}">编辑</button>
            <button class="sc-version" data-act="version" data-kind="mcp" data-idx="${i}" title="版本历史">v${m.active_version} ▾</button>
            <button class="sc-del" data-act="del" data-kind="mcp" data-idx="${i}" title="删除">✕</button>
          </td>
        </tr>`;
      }).join('')}</tbody>
    </table>` : '<div class="pane-empty">暂无 MCP，点右上角新增</div>';
  bindManagedRow('#mcp-list', 'mcp');
}

// Same row contract as renderMcpList; skills just have no transport column.
function renderSkillList() {
  const list = S.managed.skills || [];
  const el = $('#skill-list');
  if (!el) return;
  el.innerHTML = list.length ? `
    <table class="settings-table">
      <thead><tr><th>名称</th><th>路径</th><th>描述</th><th>版本</th><th>状态</th><th class="st-actions"></th></tr></thead>
      <tbody>${list.map((s, i) => `
        <tr class="settings-row ${s.enabled ? '' : 'disabled'}" data-kind="skill" data-idx="${i}">
          <td>${esc(s.name)}</td>
          <td class="st-mono st-ellipsis" title="${esc(s.path || '')}">${esc(s.path || '—')}</td>
          <td class="st-ellipsis" title="${esc(s.description || '')}">${esc(s.description || '—')}</td>
          <td class="st-mono">v${s.active_version}</td>
          <td>${s.enabled ? '启用' : '禁用'}</td>
          <td class="st-actions">
            <button class="sc-edit" data-act="edit" data-kind="skill" data-idx="${i}">编辑</button>
            <button class="sc-version" data-act="version" data-kind="skill" data-idx="${i}" title="版本历史">v${s.active_version} ▾</button>
            <button class="sc-del" data-act="del" data-kind="skill" data-idx="${i}" title="删除">✕</button>
          </td>
        </tr>`).join('')}</tbody>
    </table>` : '<div class="pane-empty">暂无技能，点右上角导入</div>';
  bindManagedRow('#skill-list', 'skill');
}

// Grants matrix: one row per capability, one checkbox per (user, capability).
// A toggle POSTs that single pair, so one click never rewrites the whole table.
function renderGrants() {
  const grants = S.managed.grants || [];
  const mcp = S.managed.mcp || [];
  const skills = S.managed.skills || [];
  const el = $('#grants-list');
  if (!el) return;
  const users = Array.from(new Set(grants.map((g) => g.username))).sort();
  const rows = [];
  for (const m of mcp) rows.push({ kind: 'mcp', id: m.id, name: m.name });
  for (const s of skills) rows.push({ kind: 'skill', id: s.id, name: s.name });
  if (rows.length === 0) {
    el.innerHTML = '<div class="pane-empty">暂无可授权的能力</div>';
    return;
  }
  const user = S.grantUser || (users[0] || '');
  el.innerHTML = `
    <label class="field"><span>用户名<em>普通用户的 CAS 账号</em></span>
      <input id="grant-user" type="text" value="${esc(user)}" placeholder="zhangsan" autocomplete="off" />
    </label>
    <table class="grants-table">
      <thead><tr><th>类型</th><th>名称</th><th>已授权</th></tr></thead>
      <tbody>
        ${rows.map((r) => {
          const allowed = grants.some((g) => g.kind === r.kind && g.cap_id === r.id && g.username === user);
          return `<tr>
            <td>${r.kind === 'mcp' ? 'MCP' : '技能'}</td>
            <td>${esc(r.name)}</td>
            <td><input type="checkbox" data-kind="${r.kind}" data-cap="${esc(r.id)}" ${allowed ? 'checked' : ''} /></td>
          </tr>`;
        }).join('')}
      </tbody>
    </table>`;
  const userInput = $('#grant-user');
  if (userInput) {
    userInput.onchange = () => {
      S.grantUser = userInput.value.trim();
      renderGrants();
    };
  }
  el.querySelectorAll('input[type=checkbox][data-cap]').forEach((cb) => {
    cb.onchange = async () => {
      const user = $('#grant-user')?.value.trim();
      if (!user) {
        appendNote('请先填写用户名', 'error');
        cb.checked = !cb.checked;
        return;
      }
      try {
        await api('/api/capabilities/grants', {
          method: 'POST',
          body: JSON.stringify({
            kind: cb.dataset.kind,
            cap_id: cb.dataset.cap,
            username: user,
            allowed: cb.checked,
          }),
        });
        await loadGrants();
        appendNote('授权已更新');
      } catch (err) {
        appendNote(`授权失败：${err.message}`, 'error');
        cb.checked = !cb.checked;
      }
    };
  });
}

// Double-click and the action buttons share one editor. Deleting also drops
// the capability's version history on the server, hence the confirmation.
function bindManagedRow(rootSel, kind) {
  const root = $(rootSel);
  if (!root) return;
  const plural = kind === 'mcp' ? 'mcp' : 'skills'; // endpoint segment
  root.querySelectorAll('tr.settings-row').forEach((row) => {
    row.ondblclick = () => openManagedEditor(kind, Number(row.dataset.idx));
  });
  root.querySelectorAll('[data-act=edit]').forEach((btn) => {
    btn.onclick = (e) => { e.stopPropagation(); openManagedEditor(kind, Number(btn.dataset.idx)); };
  });
  root.querySelectorAll('[data-act=version]').forEach((btn) => {
    btn.onclick = (e) => { e.stopPropagation(); openVersionPanel(kind, Number(btn.dataset.idx)); };
  });
  root.querySelectorAll('.sc-del').forEach((btn) => {
    btn.onclick = async (e) => {
      e.stopPropagation();
      const list = kind === 'mcp' ? S.managed.mcp : S.managed.skills;
      const item = list[Number(btn.dataset.idx)];
      if (!item || !item.id) return;
      if (!confirm(`删除 ${item.name}？历史版本也会一并删除`)) return;
      try {
        await api(`/api/capabilities/${plural}/${item.id}`, { method: 'DELETE' });
        if (kind === 'mcp') await loadManagedMcp(); else await loadManagedSkills();
        await loadCapabilities();
        appendNote('已删除');
      } catch (err) {
        appendNote(`删除失败：${err.message}`, 'error');
      }
    };
  });
}

/* Open the popup editor for an MCP / Skill row. Saving hits the dedicated
   endpoint from inside the editor so the whole-settings footer is untouched. */
function openManagedEditor(kind, idx) {
  const list = kind === 'mcp' ? S.managed.mcp : S.managed.skills;
  const item = list[idx];
  if (!item) return;
  S.editing = { kind, idx };
  const ed = $('#settings-editor');
  if (!ed) return;
  $('#editor-title').textContent = kind === 'mcp' ? '编辑 MCP' : '编辑技能';
  $('#editor-body').innerHTML = `<div class="editor-grid">${managedFieldsHtml(kind, item)}</div>`;
  $('#editor-save').textContent = item.id ? '保存为新版本' : '创建';
  ed.classList.remove('hidden');
  bindManagedEditorInputs('#editor-body', kind, idx);
  const first = $('#editor-body input, #editor-body textarea, #editor-body select');
  if (first) first.focus();
}

// Field declarations for the popup editor. `data-idx` is hard-coded to 0
// because the overlay renders exactly one item; the real index lives in
// S.editing.
function managedFieldsHtml(kind, item) {
  const f = settingsField;
  if (kind === 'mcp') {
    const cfg = item.config || {};
    return [
      f('mcp', 0, 'name', '名称', item.name, { placeholder: 'webfetch' }),
      f('mcp', 0, 'transport', '传输', cfg.url ? 'http' : 'stdio', {
        options: [['stdio', 'stdio（子进程）'], ['http', 'http（流式 HTTP）']],
      }),
      cfg.url
        ? f('mcp', 0, 'url', 'URL', cfg.url, { wide: true, placeholder: 'https://mcp.example.com/mcp' })
        : f('mcp', 0, 'command', '命令', cfg.command || '', { wide: true, placeholder: 'npx' }),
      `<label class="field wide"><span>参数 args<em>JSON 数组</em></span>
        <textarea data-kind="mcp" data-idx="0" data-field="args" rows="2"
          placeholder='["-y", "@modelcontextprotocol/server-filesystem", "C:\\path"]'>${esc(JSON.stringify(cfg.args || []))}</textarea>
      </label>`,
      `<label class="field wide"><span>环境变量 env<em>JSON 对象；值显示 -keep 表示保留原值，输入 - 清除</em></span>
        <textarea data-kind="mcp" data-idx="0" data-field="env" rows="3"
          placeholder='{"API_TOKEN":"-keep"}'>${esc(JSON.stringify(cfg.env || {}))}</textarea>
      </label>`,
      `<label class="field wide"><span>HTTP 头 headers<em>仅 HTTP；同上 -keep / - 清除</em></span>
        <textarea data-kind="mcp" data-idx="0" data-field="headers" rows="2"
          placeholder='{"Authorization":"-keep"}'>${esc(JSON.stringify(cfg.headers || {}))}</textarea>
      </label>`,
      f('mcp', 0, 'note', '版本说明', item.note || '', { wide: true, placeholder: '例如：更新 token' }),
      `<label class="field wide" style="flex-direction:row;align-items:center;gap:8px;">
        <input type="checkbox" data-kind="mcp" data-idx="0" data-field="enabled" ${item.enabled ? 'checked' : ''} />
        <span>启用</span>
      </label>`,
    ].join('');
  }
  return [
    f('skill', 0, 'name', '名称', item.name),
    f('skill', 0, 'path', '路径', item.path, { wide: true, placeholder: 'D:\\skills\\code-review' }),
    f('skill', 0, 'description', '描述', item.description, { wide: true, textarea: true, rows: 2 }),
    f('skill', 0, 'note', '版本说明', item.note || '', { wide: true, placeholder: '保存时写入的备注' }),
    `<label class="field wide" style="flex-direction:row;align-items:center;gap:8px;">
      <input type="checkbox" data-kind="skill" data-idx="0" data-field="enabled" ${item.enabled ? 'checked' : ''} />
      <span>启用</span>
    </label>`,
  ].join('');
}

/* MCP config fields that live inside item.config rather than on the item top
   level. managedPayload reads command/url/args/env/headers from item.config, so
   the editor must write them there or every edit to these fields is lost. */
const CONFIG_FIELDS = new Set(['command', 'url', 'args', 'env', 'headers']);

// Inputs write straight into the in-memory item (same contract as the model
// editor). Switching transport swaps the URL/command control, so the freshly
// inserted element is rebound by hand.
function bindManagedEditorInputs(rootSel, kind, idx) {
  const root = $(rootSel);
  if (!root) return;
  const list = kind === 'mcp' ? S.managed.mcp : S.managed.skills;
  const item = list[idx];
  if (!item) return;
  root.querySelectorAll('[data-field]').forEach((el) => {
    const handler = () => {
      const field = el.dataset.field;
      if (field === 'transport') {
        item._switchTransport = el.value;
        // Toggle the URL/command field in-place so the editor reflects transport.
        const cfg = item.config || (item.config = {});
        const wrap = el.closest('.editor-grid');
        if (!wrap) return;
        const existing = wrap.querySelector('[data-field=url], [data-field=command]');
        const label = existing?.closest('label.field');
        if (label) {
          const target = el.value === 'http' ? 'url' : 'command';
          if (existing.dataset.field !== target) {
            label.outerHTML = el.value === 'http'
              ? settingsField('mcp', 0, 'url', 'URL', cfg.url || '', { wide: true, placeholder: 'https://mcp.example.com/mcp' })
              : settingsField('mcp', 0, 'command', '命令', cfg.command || '', { wide: true, placeholder: 'npx' });
            // Rebind the freshly-inserted control.
            const next = wrap.querySelector(`[data-field=${target}]`);
            if (next) {
              next.oninput = next.onchange = () => { item.config[target] = next.value; };
            }
          }
        }
        return;
      }
      if (el.type === 'checkbox') item[field] = el.checked;
      else if (CONFIG_FIELDS.has(field)) {
        // command/url/args/env/headers live inside item.config (that's where
        // managedPayload reads them), NOT on the item top level. Writing them
        // to the top level silently lost every edit to these fields.
        if (!item.config) item.config = {};
        item.config[field] = el.value;
      }
      else item[field] = el.value;
    };
    el.oninput = handler;
    el.onchange = handler;
  });
}

// MCP / skills save immediately through their own endpoint; the footer 保存配置
// button never submits them. The capabilities cache is refreshed afterwards so
// the agent panel shows the new version without a restart.
async function saveManagedEditor() {
  const ed = S.editing;
  if (!ed || (ed.kind !== 'mcp' && ed.kind !== 'skill')) return;
  const list = ed.kind === 'mcp' ? S.managed.mcp : S.managed.skills;
  const item = list[ed.idx];
  if (!item) return;
  if (!item.name || !item.name.trim()) {
    appendNote('名称不能为空', 'error');
    return;
  }
  try {
    await api(`/api/capabilities/${ed.kind === 'mcp' ? 'mcp' : 'skills'}`, {
      method: 'POST',
      body: JSON.stringify(managedPayload(ed.kind, item)),
    });
    closeSettingsEditor();
    if (ed.kind === 'mcp') await loadManagedMcp(); else await loadManagedSkills();
    await loadCapabilities();
    appendNote('已保存为新版本');
  } catch (err) {
    appendNote(`保存失败：${err.message}`, 'error');
  }
}

// Build the POST body. The selected transport decides whether url or command
// is sent; args/env/headers may still be text from the textareas and are parsed
// leniently. A lone "-" is rewritten to the -clear sentinel the server
// understands as "forget the stored secret".
function managedPayload(kind, item) {
  if (kind === 'mcp') {
    const cfg = {};
    const transport = item._switchTransport || (item.config?.url ? 'http' : 'stdio');
    if (transport === 'http') cfg.url = (item.config?.url || '').trim();
    else cfg.command = (item.config?.command || '').trim();
    // args/env/headers: parse as JSON; fall back to raw
    const parseJson = (v, fallback) => {
      if (typeof v !== 'string') return v || fallback;
      try { return JSON.parse(v); } catch { return fallback; }
    };
    cfg.args = parseJson(item.config?.args, []);
    cfg.env = parseJson(item.config?.env, {});
    cfg.headers = parseJson(item.config?.headers, {});
    // env/headers: "-" clears the stored secret; anything else overwrites
    for (const key of ['env', 'headers']) {
      const obj = cfg[key];
      if (obj && typeof obj === 'object') {
        for (const [k, v] of Object.entries(obj)) {
          if (v === '-') obj[k] = '-clear';
        }
      }
    }
    return {
      id: item.id || null,
      name: item.name,
      config: cfg,
      enabled: item.enabled !== false,
      note: item.note || '',
    };
  }
  return {
    id: item.id || null,
    name: item.name,
    path: item.path || '',
    description: item.description || '',
    enabled: item.enabled !== false,
    note: item.note || '',
  };
}

