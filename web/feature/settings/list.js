'use strict';

/* settings/list.js — model / workspace / role master tables and their popup
   editor. Rows are one line each so a long list fits on screen; 编辑 (or
   double-click, or ＋ 新增) opens the shared #settings-editor overlay. Edits
   write straight into the in-memory S.settings item, so switching tabs or
   re-rendering never loses what the admin just typed. */

/* ---- Settings list: master table + popup editor ----------------------- */
/* Each entity renders as ONE row in a compact table so a long list fits on
   screen without scrolling past tall cards. Row "编辑" (or double-click, or the
   ＋ 新增 button) opens the popup editor overlay, which binds its inputs
   straight into the in-memory S.settings / S.managed item (same contract as the
   old in-place cards): models/workspaces/roles stay dirty until the footer
   保存配置 submits the whole settings payload; MCP/Skills save immediately via
   their own endpoints from inside the editor. */

// Rebuild the three master tables (models / workspaces / roles) from
// S.settings and rebind their rows; the ● marker follows the active_* ids.
function renderSettingsList() {
  const st = S.settings;
  if (!st) return;
  const models = st.models || [];
  $('#model-list').innerHTML = models.length ? `
    <table class="settings-table">
      <thead><tr><th class="st-current"></th><th>名称</th><th>Provider</th><th>模型 ID</th><th>Base URL</th><th class="st-actions"></th></tr></thead>
      <tbody>${models.map((m, i) => `
        <tr class="settings-row ${m.id === st.active_model_id ? 'active' : ''}" data-kind="model" data-idx="${i}">
          <td class="st-current"><button class="sc-current" data-kind="model" data-idx="${i}"
            title="${m.id === st.active_model_id ? '当前使用' : '设为当前'}">${m.id === st.active_model_id ? '● 当前' : '○ 设为当前'}</button></td>
          <td>${esc(m.name || '')}${rateLimitBadge(m)}</td>
          <td>${esc(m.provider || '')}</td>
          <td class="st-mono">${esc(m.model_id || '—')}</td>
          <td class="st-mono st-ellipsis" title="${esc(m.base_url || '')}">${esc(m.base_url || '—')}</td>
          <td class="st-actions">${rowActions('model', i, m.id === st.active_model_id)}</td>
        </tr>`).join('')}</tbody>
    </table>` : '<div class="pane-empty">暂无模型，点右上角新增</div>';

  const workspaces = st.workspaces || [];
  $('#workspace-list').innerHTML = workspaces.length ? `
    <table class="settings-table">
      <thead><tr><th class="st-current"></th><th>名称</th><th>绝对路径</th><th class="st-actions"></th></tr></thead>
      <tbody>${workspaces.map((w, i) => `
        <tr class="settings-row ${w.id === st.active_workspace_id ? 'active' : ''}" data-kind="workspace" data-idx="${i}">
          <td class="st-current"><button class="sc-current" data-kind="workspace" data-idx="${i}"
            title="${w.id === st.active_workspace_id ? '当前使用' : '设为当前'}">${w.id === st.active_workspace_id ? '● 当前' : '○ 设为当前'}</button></td>
          <td>${esc(w.name || '')}</td>
          <td class="st-mono st-ellipsis" title="${esc(w.path || '')}">${esc(w.path || '—')}</td>
          <td class="st-actions">${rowActions('workspace', i, w.id === st.active_workspace_id)}</td>
        </tr>`).join('')}</tbody>
    </table>` : '<div class="pane-empty">暂无工作区，点右上角新增</div>';

  const roles = st.roles || [];
  $('#role-list').innerHTML = roles.length ? `
    <table class="settings-table">
      <thead><tr><th class="st-current"></th><th>名称</th><th>描述</th><th>类型</th><th class="st-actions"></th></tr></thead>
      <tbody>${roles.map((r, i) => `
        <tr class="settings-row ${r.id === st.active_role_id ? 'active' : ''}" data-kind="role" data-idx="${i}">
          <td class="st-current"><button class="sc-current" data-kind="role" data-idx="${i}"
            title="${r.id === st.active_role_id ? '当前使用' : '设为当前'}">${r.id === st.active_role_id ? '● 当前' : '○ 设为当前'}</button></td>
          <td>${esc(r.name || '')}</td>
          <td class="st-ellipsis" title="${esc(r.description || '')}">${esc(r.description || '—')}</td>
          <td>${r.builtin ? '内置' : '自定义'}</td>
          <td class="st-actions">${rowActions('role', i, r.id === st.active_role_id, r.builtin)}</td>
        </tr>`).join('')}</tbody>
    </table>` : '<div class="pane-empty">暂无角色，点右上角新增</div>';

  bindSettingsRows('#model-list', 'model');
  bindSettingsRows('#workspace-list', 'workspace');
  bindSettingsRows('#role-list', 'role');
  renderUserDefaults(st);
}

function rowActions(kind, idx, isCurrent, hideDelete) {
  const del = hideDelete ? '' : `<button class="sc-del" data-act="del" data-kind="${kind}" data-idx="${idx}" title="删除">✕</button>`;
  // Models get a 克隆 shortcut: same endpoint/key, one new model ID to type.
  const clone = kind === 'model'
    ? `<button class="sc-edit sc-clone" data-act="clone" data-kind="model" data-idx="${idx}" title="复制该模型的 Provider / Base URL / Key，只改模型 ID">克隆</button>`
    : '';
  return `${clone}<button class="sc-edit" data-act="edit" data-kind="${kind}" data-idx="${idx}">编辑</button>${del}`;
}

/// Compact marker for a model with a call throttle, e.g. "≤12/分 · ≥5s".
function rateLimitBadge(m) {
  const parts = [];
  if (Number(m.rpm_per_min) > 0) parts.push(`≤${Number(m.rpm_per_min)}/分`);
  if (Number(m.min_interval_ms) > 0) {
    const secs = Number(m.min_interval_ms) / 1000;
    parts.push(`≥${secs % 1 ? secs.toFixed(1) : secs}s`);
  }
  if (!parts.length) return '';
  return ` <span class="badge" title="模型调用频率限制">${esc(parts.join(' · '))}</span>`;
}

/// Duplicate a model profile. The key itself never reaches the browser, so the
/// new row carries `api_key_from` (source id) instead: saveSettings() turns it
/// into the "@<id>" sentinel that the server resolves to the stored key.
function cloneModel(idx) {
  const models = S.settings?.models || [];
  const src = models[idx];
  if (!src) return;
  const id = `m-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
  models.push({
    id, name: `${src.name || '模型'} 副本`, provider: src.provider || 'openai',
    model_id: src.model_id || '', base_url: src.base_url || '',
    api_key: '', api_key_from: src.api_key_from || src.id,
    api_key_set: src.api_key_set, api_key_masked: src.api_key_masked,
    enabled: true, supports_vision: !!src.supports_vision,
    reasoning: !!src.reasoning, sort_order: models.length, created_at: 0,
    min_interval_ms: src.min_interval_ms || 0, rpm_per_min: src.rpm_per_min || 0,
  });
  renderSettingsList();
  openSettingsEditor('model', models.length - 1);
}

/// Bind row click / double-click / action buttons for one settings table.
function bindSettingsRows(rootSel, kind) {
  const root = $(rootSel);
  if (!root) return;
  root.querySelectorAll('tr.settings-row').forEach((row) => {
    row.ondblclick = () => openSettingsEditor(kind, Number(row.dataset.idx));
    const editBtn = row.querySelector('[data-act=edit]');
    if (editBtn) editBtn.onclick = (e) => { e.stopPropagation(); openSettingsEditor(kind, Number(row.dataset.idx)); };
    const cloneBtn = row.querySelector('[data-act=clone]');
    if (cloneBtn) cloneBtn.onclick = (e) => { e.stopPropagation(); cloneModel(Number(cloneBtn.dataset.idx)); };
  });
  root.querySelectorAll('.sc-current').forEach((btn) => {
    btn.onclick = (e) => {
      e.stopPropagation();
      const k = btn.dataset.kind;
      let list, key;
      if (k === 'model') { list = S.settings.models; key = 'active_model_id'; }
      else if (k === 'workspace') { list = S.settings.workspaces; key = 'active_workspace_id'; }
      else { list = S.settings.roles; key = 'active_role_id'; }
      const item = list[Number(btn.dataset.idx)];
      if (item) S.settings[key] = item.id;
      renderSettingsList();
    };
  });
  root.querySelectorAll('.sc-del').forEach((btn) => {
    btn.onclick = async (e) => {
      e.stopPropagation();
      const k = btn.dataset.kind;
      let list, key;
      if (k === 'model') { list = S.settings.models; key = 'active_model_id'; }
      else if (k === 'workspace') { list = S.settings.workspaces; key = 'active_workspace_id'; }
      else { list = S.settings.roles; key = 'active_role_id'; }
      const [gone] = list.splice(Number(btn.dataset.idx), 1);
      if (gone && S.settings[key] === gone.id) S.settings[key] = list[0]?.id || '';
      renderSettingsList();
    };
  });
}

/* ---- Popup editor overlay ---------------------------------------------- */
/* One overlay element (`#settings-editor`) is reused for every entity. Fields
   are declared per kind, rendered once on open, and bound back into the same
   in-memory item so the existing save paths keep working unchanged. */

/// Login tab: the model/role forced on CAS users. Rebuilt on every settings
/// render so newly added or deleted profiles are reflected immediately.
function renderUserDefaults(st) {
  const modelSel = $('#user-default-model');
  if (modelSel) {
    modelSel.innerHTML = (st.models || []).map((m) => {
      const label = m.provider === 'faux'
        ? 'faux · 离线演示'
        : `${m.provider} · ${m.model_id || m.name || '—'}`;
      return `<option value="${esc(m.id)}" title="${esc(m.name || '')}">${esc(label)}</option>`;
    }).join('');
    modelSel.value = st.user_default_model_id || st.active_model_id || '';
  }
  const roleSel = $('#user-default-role');
  if (roleSel) {
    roleSel.innerHTML = (st.roles || []).map((r) =>
      `<option value="${esc(r.id)}" title="${esc(r.description || '')}">${esc(r.name)}</option>`).join('');
    roleSel.value = st.user_default_role_id || st.active_role_id || '';
  }
}

// Field declarations per entity. `data-idx` is always 0 inside the editor;
// bindEditorInputs maps it back through S.editing.idx.
function editorFieldsHtml(kind, item) {
  const f = settingsField;
  if (kind === 'model') {
    return [
      f('model', 0, 'name', '名称', item.name),
      f('model', 0, 'provider', 'Provider', item.provider, {
        options: [['faux', 'faux · 离线演示'], ['openai', 'openai · OpenAI 兼容']],
      }),
      f('model', 0, 'model_id', '模型 ID', item.model_id, { placeholder: 'deepseek-chat' }),
      f('model', 0, 'base_url', 'Base URL', item.base_url, { placeholder: 'https://api.deepseek.com/v1' }),
      f('model', 0, 'api_key',
        `API Key ${item.api_key_set ? `已保存 ${item.api_key_masked}` : '未配置'}`,
        item.api_key || '', { type: 'password', placeholder: '留空不修改 · 输入 - 清除', wide: true }),
      `<label class="switch-row wide" style="grid-column:1 / -1;">
         <input type="checkbox" data-kind="model" data-idx="0" data-field="supports_vision"
           ${item.supports_vision ? 'checked' : ''} />
         <span><strong>支持图片（多模态）</strong><em>关闭时附加的图片会被忽略并告警</em></span>
       </label>`,
      `<label class="switch-row wide" style="grid-column:1 / -1;">
         <input type="checkbox" data-kind="model" data-idx="0" data-field="reasoning"
           ${item.reasoning ? 'checked' : ''} />
         <span><strong>推理模型（思考过程单独显示）</strong><em>开启后 reasoning_content 走「思考过程」卡片，不会混进回答；适用于 DeepSeek 等带独立思考通道的模型</em></span>
       </label>`,
      f('model', 0, 'min_interval_ms', '最小调用间隔（毫秒）', item.min_interval_ms || 0, {
        type: 'number', placeholder: '0 = 不限',
      }),
      f('model', 0, 'rpm_per_min', '每分钟最多请求数', item.rpm_per_min || 0, {
        type: 'number', placeholder: '0 = 不限',
      }),
      `<div class="field wide" style="grid-column:1 / -1;"><span>调用频率限制<em>部分模型不支持高频调用：两次请求之间至少间隔「最小调用间隔」，且每分钟不超过「每分钟最多请求数」，超出时排队等待而不是报错。限制按「接口地址 + 模型 ID + Key」生效，同一模型的会话、子 agent、压缩摘要和提交信息生成共用；两项都填 0 表示不限制（原行为）。</em></span></div>`,
    ].join('');
  }
  if (kind === 'workspace') {
    return [
      f('workspace', 0, 'name', '名称', item.name),
      f('workspace', 0, 'path', '绝对路径', item.path, { placeholder: 'D:\\workspace_rust\\rcode' }),
    ].join('');
  }
  if (kind === 'role') {
    return [
      f('role', 0, 'name', '名称', item.name),
      f('role', 0, 'description', '描述（Markdown）', item.description, { wide: true, textarea: true, rows: 2, placeholder: '一句话说明该角色用途，支持 Markdown' }),
      f('role', 0, 'prompt', '系统提示词', item.prompt, { wide: true, textarea: true, rows: 12, placeholder: '该角色的系统提示词' }),
    ].join('');
  }
  return '';
}

// Open the shared overlay for one row. The item is edited in place, so
// everything typed survives tab switches until 保存配置.
function openSettingsEditor(kind, idx) {
  if (!S.settings) return;
  const list = kind === 'model' ? S.settings.models
    : kind === 'workspace' ? S.settings.workspaces
    : S.settings.roles;
  const item = list[idx];
  if (!item) return;
  const titles = { model: '编辑模型', workspace: '编辑工作区', role: '编辑角色' };
  S.editing = { kind, idx };
  const ed = $('#settings-editor');
  if (!ed) return;
  $('#editor-title').textContent = titles[kind] || '编辑';
  $('#editor-body').innerHTML = `<div class="editor-grid">${editorFieldsHtml(kind, item)}</div>`;
  $('#editor-save').textContent = '保存到列表';
  ed.classList.remove('hidden');
  bindEditorInputs('#editor-body', kind, idx);
  const first = $('#editor-body input, #editor-body textarea, #editor-body select');
  if (first) first.focus();
}

// Hide the overlay and drop its DOM; the values already live in the item.
function closeSettingsEditor() {
  S.editing = null;
  const ed = $('#settings-editor');
  if (!ed) return;
  ed.classList.add('hidden');
  $('#editor-body').innerHTML = '';
}

/// Wire editor inputs to write into the in-memory item. `data-idx` is always 0
/// inside the editor (a single item is rendered); it maps back to S.editing.idx.
function bindEditorInputs(rootSel, kind, idx) {
  const root = $(rootSel);
  if (!root) return;
  const list = kind === 'model' ? S.settings.models
    : kind === 'workspace' ? S.settings.workspaces
    : S.settings.roles;
  const item = list[idx];
  if (!item) return;
  root.querySelectorAll('[data-field]').forEach((el) => {
    const apply = () => {
      const field = el.dataset.field;
      // Numeric fields must reach saveSettings() as numbers; a string would be
      // sent as-is and the server clamp would see 0.
      if (kind === 'model' && (field === 'min_interval_ms' || field === 'rpm_per_min')) {
        const v = Number(el.value);
        item[field] = el.value === '' || !Number.isFinite(v) || v <= 0 ? 0 : v;
        return;
      }
      item[field] = el.type === 'checkbox' ? el.checked : el.value;
    };
    el.oninput = apply;
    el.onchange = apply;
  });
}

// Nothing to persist here: inputs wrote into the item while the admin typed.
// Closing the overlay and repainting the list is the whole save action.
function saveSettingsEditor() {
  const ed = S.editing;
  if (!ed || !S.settings) return;
  // Values were written into the item on every input; just flush UI.
  closeSettingsEditor();
  renderSettingsList();
  renderUserDefaults(S.settings);
}
