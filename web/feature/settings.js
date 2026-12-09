'use strict';

/* settings — global config.sqlite editing: model / workspace / role cards with
   in-place field editing, plus the misc KV form, organized in tabs (models /
   workspaces / roles / misc). Re-rendering rebuilds the DOM, so every input
   writes straight back into S.settings oninput/onchange, or "set current" /
   "delete" would lose the values the user just typed. */

/* Tabs are visual-only: all four panes' inputs stay live in S.settings, so
   switching tabs never loses unsaved edits and 保存配置 submits everything. */
function switchSettingsTab(tab) {
  S.settingsTab = tab;
  $$('.settings-tab').forEach((btn) => btn.classList.toggle('active', btn.dataset.stab === tab));
  $$('.settings-pane').forEach((pane) => pane.classList.toggle('active', pane.dataset.pane === tab));
  // Managed-capability tabs lazy-load their data on first view so the main
  // settings payload stays small; re-visiting re-fetches to reflect edits.
  if (!isAdmin()) return;
  if (tab === 'mcp') loadManagedMcp().catch((e) => appendNote(`读取 MCP 失败：${e.message}`, 'error'));
  else if (tab === 'skills') loadManagedSkills().catch((e) => appendNote(`读取技能失败：${e.message}`, 'error'));
  else if (tab === 'grants') {
    // The grants table is rendered from S.managed.mcp / S.managed.skills, so
    // those lists must be populated BEFORE loadGrants() renders. Awaiting them
    // avoids the race where loadGrants() resolves first and renders an empty
    // authorisation table even though skills/MCP are already imported.
    Promise.all([
      loadManagedMcp().catch(() => {}),
      loadManagedSkills().catch(() => {}),
    ]).then(() => loadGrants().catch((e) => appendNote(`读取授权失败：${e.message}`, 'error')));
  }
}

function settingsField(kind, idx, field, label, value, opts = {}) {
  let control;
  if (opts.textarea) {
    control = `<textarea data-kind="${kind}" data-idx="${idx}" data-field="${field}" rows="${opts.rows || 6}" placeholder="${esc(opts.placeholder || '')}">${esc(value ?? '')}</textarea>`;
  } else if (opts.options) {
    control = `<select data-kind="${kind}" data-idx="${idx}" data-field="${field}">${opts.options
      .map(([v, t]) => `<option value="${esc(v)}" ${v === value ? 'selected' : ''}>${esc(t)}</option>`)
      .join('')}</select>`;
  } else {
    control = `<input type="${opts.type || 'text'}" data-kind="${kind}" data-idx="${idx}" data-field="${field}"
         value="${esc(value ?? '')}" placeholder="${esc(opts.placeholder || '')}" autocomplete="off" />`;
  }
  return `<label class="field ${opts.wide ? 'wide' : ''}"><span>${esc(label)}</span>${control}</label>`;
}

/* ---- Managed capabilities (MCP / Skills) ------------------------------ */
/* Data lives in the global config.sqlite `mcp` and `skills` tables, with a
   version history snapshot on every save. Each card is a live editor: fields
   write straight into S.managed.mcp / S.managed.skills. The 保存配置 button
   in the footer is NOT used for these tabs — they save immediately via the
   dedicated endpoints so adding one doesn't accidentally submit the model
   list. */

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

/* ---- Settings list: master table + popup editor ----------------------- */
/* Each entity renders as ONE row in a compact table so a long list fits on
   screen without scrolling past tall cards. Row "编辑" (or double-click, or the
   ＋ 新增 button) opens the popup editor overlay, which binds its inputs
   straight into the in-memory S.settings / S.managed item (same contract as the
   old in-place cards): models/workspaces/roles stay dirty until the footer
   保存配置 submits the whole settings payload; MCP/Skills save immediately via
   their own endpoints from inside the editor. */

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
          <td>${esc(m.name || '')}</td>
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
  return `<button class="sc-edit" data-act="edit" data-kind="${kind}" data-idx="${idx}">编辑</button>${del}`;
}

/// Bind row click / double-click / action buttons for one settings table.
function bindSettingsRows(rootSel, kind) {
  const root = $(rootSel);
  if (!root) return;
  root.querySelectorAll('tr.settings-row').forEach((row) => {
    row.ondblclick = () => openSettingsEditor(kind, Number(row.dataset.idx));
    const editBtn = row.querySelector('[data-act=edit]');
    if (editBtn) editBtn.onclick = (e) => { e.stopPropagation(); openSettingsEditor(kind, Number(row.dataset.idx)); };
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
      item[el.dataset.field] = el.type === 'checkbox' ? el.checked : el.value;
    };
    el.oninput = apply;
    el.onchange = apply;
  });
}

function saveSettingsEditor() {
  const ed = S.editing;
  if (!ed || !S.settings) return;
  // Values were written into the item on every input; just flush UI.
  closeSettingsEditor();
  renderSettingsList();
  renderUserDefaults(S.settings);
}

/* ---- Managed capabilities (MCP / Skills) ------------------------------ */
/* Data lives in the global config.sqlite `mcp` and `skills` tables, with a
   version history snapshot on every save. Each row opens the same popup
   editor; 保存 inside the editor POSTs the dedicated endpoint immediately (the
   footer 保存配置 button is NOT used for these tabs). */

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

/// Load the auth view into the 登录 tab (admin only). Fields are masked by the
/// server: password is never returned, so the input stays blank = "keep".
async function loadAuthSettings() {
  if (!isAdmin()) return;
  try {
    const a = await api('/api/auth/settings');
    $('#auth-enabled').checked = !!a.enabled;
    $('#auth-admin-user').value = a.admin_user || 'admin';
    $('#auth-admin-pass').value = '';
    $('#auth-user-mode').value = a.user_mode || 'cas';
    $('#auth-ttl').value = a.session_ttl_secs || 43200;
    $('#cas-server-url').value = a.cas.server_url || '';
    $('#cas-login-path').value = a.cas.login_path || '/login';
    $('#cas-validate-path').value = a.cas.validate_path || '/validate';
    $('#cas-logout-path').value = a.cas.logout_path || '/logout';
    $('#cas-service-path').value = a.cas.service_path || '/api/auth/cas/callback';
    $('#cas-srcsys').value = a.cas.srcsys || '';
    $('#cas-tls-reject').checked = a.cas.tls_reject !== false;
    $('#ldap-server-url').value = (a.ldap && a.ldap.server_url) || '';
    $('#ldap-bind-dn').value = (a.ldap && a.ldap.bind_dn_template) || '{}@corp.com';
    $('#ldap-use-starttls').checked = !!(a.ldap && a.ldap.use_starttls);
    $('#ldap-tls-reject').checked = !a.ldap || a.ldap.tls_reject !== false;
    $('#ldap-timeout').value = (a.ldap && a.ldap.timeout_secs) || 5;
    $('#oauth2-client-id').value = (a.oauth2 && a.oauth2.client_id) || '';
    // Client secret is never returned by the server: the field stays blank =
    // "keep existing". "-" clears.
    $('#oauth2-client-secret').value = '';
    $('#oauth2-authorize-url').value = (a.oauth2 && a.oauth2.authorize_url) || '';
    $('#oauth2-token-url').value = (a.oauth2 && a.oauth2.token_url) || '';
    $('#oauth2-userinfo-url').value = (a.oauth2 && a.oauth2.userinfo_url) || '';
    $('#oauth2-username-field').value = (a.oauth2 && a.oauth2.userinfo_username_field) || 'preferred_username';
    $('#oauth2-scope').value = (a.oauth2 && a.oauth2.scope) || '';
    $('#oauth2-tls-reject').checked = !a.oauth2 || a.oauth2.tls_reject !== false;
    $('#oauth2-timeout').value = (a.oauth2 && a.oauth2.timeout_secs) || 10;
    // Reflect which of the three (mutually exclusive) SSO sections is active.
    syncAuthSections();
  } catch (err) {
    appendNote(`读取登录配置失败：${err.message}`, 'error');
  }
}

/// Build the auth patch from the form and PUT it to the dedicated endpoint.
async function saveAuthSettings() {
  if (!isAdmin()) return;
  const patch = {
    enabled: $('#auth-enabled').checked,
    admin_user: $('#auth-admin-user').value.trim(),
    admin_password: $('#auth-admin-pass').value,
    user_mode: $('#auth-user-mode').value,
    session_ttl_secs: Number($('#auth-ttl').value) || 43200,
    cas_server_url: $('#cas-server-url').value.trim(),
    cas_login_path: $('#cas-login-path').value.trim(),
    cas_validate_path: $('#cas-validate-path').value.trim(),
    cas_logout_path: $('#cas-logout-path').value.trim(),
    cas_service_path: $('#cas-service-path').value.trim(),
    cas_srcsys: $('#cas-srcsys').value.trim(),
    cas_tls_reject: $('#cas-tls-reject').checked,
    ldap_server_url: $('#ldap-server-url').value.trim(),
    ldap_bind_dn_template: $('#ldap-bind-dn').value.trim(),
    ldap_use_starttls: $('#ldap-use-starttls').checked,
    ldap_tls_reject: $('#ldap-tls-reject').checked,
    ldap_timeout_secs: Number($('#ldap-timeout').value) || 5,
    oauth2_client_id: $('#oauth2-client-id').value.trim(),
    oauth2_client_secret: $('#oauth2-client-secret').value,
    oauth2_authorize_url: $('#oauth2-authorize-url').value.trim(),
    oauth2_token_url: $('#oauth2-token-url').value.trim(),
    oauth2_userinfo_url: $('#oauth2-userinfo-url').value.trim(),
    oauth2_userinfo_username_field: $('#oauth2-username-field').value.trim(),
    oauth2_scope: $('#oauth2-scope').value.trim(),
    oauth2_tls_reject: $('#oauth2-tls-reject').checked,
    oauth2_timeout_secs: Number($('#oauth2-timeout').value) || 10,
  };
  await api('/api/auth/settings', { method: 'PUT', body: JSON.stringify(patch) });
  $('#auth-admin-pass').value = '';
  $('#oauth2-client-secret').value = '';
  await loadAuth();
}

/// Only the section matching the selected 普通用户登录模式 is relevant: CAS /
/// LDAP / OAuth2 are mutually exclusive, so hide the other two to make the
/// active configuration obvious. All three stay reachable by switching the
/// dropdown, so nothing is lost.
function syncAuthSections() {
  const mode = $('#auth-user-mode').value;
  const show = (id, on) => {
    const el = document.getElementById(id);
    if (el) el.classList.toggle('hidden', !on);
  };
  show('oauth2-section', mode === 'oauth2');
  // CAS settings live in a section without a dedicated id (they are the first
  // .settings-section in the 登录 pane); tag it dynamically so we can hide it.
  const panes = document.querySelectorAll('.settings-pane[data-pane="login"] .settings-section');
  panes.forEach((sec) => {
    if (sec.id === 'oauth2-section') return;
    const head = sec.querySelector('.settings-head strong');
    const title = head ? head.textContent : '';
    if (title === '普通用户默认配置') return; // applies to every mode
    if (title === 'CAS 服务器') { sec.classList.toggle('hidden', mode !== 'cas'); return; }
    if (title === 'LDAP 登录') { sec.classList.toggle('hidden', mode !== 'ldap'); }
  });
}

document.addEventListener('change', (e) => {
  if (e.target && e.target.id === 'auth-user-mode') syncAuthSections();
});

/// Show the uploaded icon preview; hide the element when only a glyph is set.
function renderIconPreview(value) {
  const img = $('#cfg-icon-preview');
  if (!img) return;
  if (value && value.startsWith('data:')) {
    img.src = value;
    img.style.display = 'inline-block';
  } else {
    img.removeAttribute('src');
    img.style.display = 'none';
  }
}

/// Wire the icon upload / clear buttons. The picked file is read as a data
/// URL and written straight into S.settings.site_icon (survives re-render and
/// is submitted on 保存配置).
function bindIconUpload() {
  const btn = $('#btn-upload-icon');
  const file = $('#cfg-site-icon-file');
  const clear = $('#btn-clear-icon');
  if (btn && file && !file.dataset.bound) {
    file.dataset.bound = '1';
    btn.onclick = () => file.click();
    file.onchange = () => {
      const f = file.files && file.files[0];
      if (!f) return;
      const reader = new FileReader();
      reader.onload = () => {
        S.settings.site_icon = reader.result; // data URL
        renderIconPreview(S.settings.site_icon);
      };
      reader.readAsDataURL(f);
      file.value = '';
    };
  }
  if (clear) {
    clear.onclick = () => {
      S.settings.site_icon = $('#cfg-site-icon').value.trim() || 'r';
      renderIconPreview(S.settings.site_icon);
    };
  }
  const glyph = $('#cfg-site-icon');
  if (glyph && !glyph.dataset.bound) {
    glyph.dataset.bound = '1';
    // Typing in the glyph field replaces any uploaded image (the two are
    // mutually exclusive: an image wins over a glyph until cleared).
    glyph.oninput = () => {
      S.settings.site_icon = glyph.value.trim() || 'r';
      renderIconPreview(S.settings.site_icon);
    };
  }
}

// ---- Memory embedding config (semantic retrieval) ----
// The embedding block edits `S.settings.embedding` in place; saveSettings()
// serialises it back via collectEmbeddingConfig(). Each model row edits the
// array directly, so the UI has no separate temp state to reconcile.

function renderEmbeddingConfig() {
  const emb = S.settings.embedding
    || { enabled: false, active_model: '', models: [] };
  if (!S.settings.embedding) S.settings.embedding = emb;
  const wrap = $('#cfg-embedding-models');
  if (!wrap) return;
  $('#cfg-embedding-enabled').checked = emb.enabled !== false;
  $('#cfg-embedding-enabled').onchange = () => {
    emb.enabled = $('#cfg-embedding-enabled').checked;
  };
  const sel = $('#cfg-embedding-active');
  sel.innerHTML = '';
  (emb.models || []).forEach((m) => {
    const opt = document.createElement('option');
    opt.value = m.id;
    opt.textContent = m.label || m.id;
    sel.appendChild(opt);
  });
  sel.value = emb.active_model || '';
  sel.onchange = () => { emb.active_model = sel.value; };

  wrap.innerHTML = '';
  (emb.models || []).forEach((m, i) => {
    const row = document.createElement('div');
    row.className = 'emb-model-row';
    row.innerHTML = `
      <div class="emb-grid">
        <label class="field"><span>名称</span><input data-f="label" value="${esc(m.label || '')}" placeholder="Qwen3-VL-Embedding-8B" /></label>
        <label class="field"><span>接口地址 (base_url)</span><input data-f="base_url" value="${esc(m.base_url || '')}" placeholder="https://ai.gitee.com/v1" /></label>
        <label class="field"><span>模型 ID</span><input data-f="model" value="${esc(m.model || '')}" placeholder="Qwen3-VL-Embedding-8B" /></label>
        <label class="field"><span>API Key</span><input data-f="api_key" type="password" value="${esc(m.api_key || '')}" placeholder="留空沿用已存 Key" /></label>
        <label class="field"><span>向量维度 (可选)</span><input data-f="dimensions" type="number" min="0" value="${m.dimensions ?? ''}" placeholder="自动" /></label>
      </div>
      <button type="button" class="btn btn-sm emb-del">移除</button>`;
    row.querySelectorAll('[data-f]').forEach((inp) => {
      inp.oninput = () => {
        const f = inp.dataset.f;
        if (f === 'dimensions') {
          const v = Number(inp.value);
          m.dimensions = inp.value === '' ? null : (v > 0 ? v : null);
        } else {
          m[f] = inp.value;
        }
      };
    });
    row.querySelector('.emb-del').onclick = () => {
      emb.models.splice(i, 1);
      if (emb.active_model === m.id) emb.active_model = emb.models[0]?.id || '';
      renderEmbeddingConfig();
    };
    wrap.appendChild(row);
  });
  const add = $('#btn-add-embedding');
  if (add) {
    add.onclick = () => {
      const id = 'emb-' + Math.random().toString(36).slice(2, 8);
      emb.models.push({
        id, label: '', base_url: 'https://ai.gitee.com/v1',
        api_key: '', model: '', dimensions: null,
      });
      if (!emb.active_model) emb.active_model = id;
      renderEmbeddingConfig();
    };
  }
}

function collectEmbeddingConfig() {
  const emb = S.settings.embedding;
  if (!emb) return undefined;
  return {
    enabled: emb.enabled !== false,
    active_model: emb.active_model || '',
    models: (emb.models || []).map((m) => ({
      id: m.id, label: m.label || '', base_url: m.base_url || '',
      api_key: m.api_key || '', model: m.model || '',
      dimensions: m.dimensions ?? null,
    })),
  };
}

async function openSettings() {
  if (!isAdmin()) return; // settings are admin-only; regular users never see them
  try {
    S.settings = await api('/api/settings');
    await loadAuthSettings();
    $('#cfg-auto').checked = !!S.settings.auto_approve;
    $('#cfg-connect-timeout').value = S.settings.connect_timeout_secs ?? 30;
    $('#cfg-idle-timeout').value = S.settings.stream_idle_timeout_secs ?? 180;
    $('#cfg-retry-attempts').value = S.settings.retry_max_attempts ?? 3;
    $('#cfg-retry-interval').value = S.settings.retry_interval_secs ?? 5;
    $('#cfg-max-tokens').value = S.settings.max_tokens ?? 8192;
    $('#cfg-proxy-url').value = S.settings.proxy_url || '';
    $('#cfg-https-proxy').value = S.settings.https_proxy || '';
    $('#cfg-compaction').checked = S.settings.compaction_enabled !== false;
    $('#cfg-compaction-threshold').value = S.settings.compaction_threshold_ratio ?? 0.8;
    $('#cfg-compaction-retain').value = S.settings.compaction_retain_ratio ?? 0.16;
    $('#cfg-memory').checked = S.settings.memory_enabled !== false;
    renderEmbeddingConfig();
    $('#cfg-site-title').value = S.settings.site_title || 'rcode';
    $('#cfg-site-icon').value = S.settings.site_icon && S.settings.site_icon.startsWith('data:') ? '' : (S.settings.site_icon || 'r');
    renderIconPreview(S.settings.site_icon);
    bindIconUpload();
    renderSettingsList();
    $('#cfg-status').textContent =
      `${S.settings.models.length} 个模型 · ${S.settings.workspaces.length} 个工作区`;
    switchSettingsTab(S.settingsTab || 'models');
    $('#settings').classList.remove('hidden');
  } catch (err) { appendNote(`读取设置失败：${err.message}`, 'error'); }
}

async function saveSettings() {
  if (!S.settings) return;
  const patch = {
    models: (S.settings.models || []).map((m) => ({
      id: m.id, name: m.name, provider: m.provider, model_id: m.model_id || '',
      base_url: m.base_url || '', api_key: m.api_key || '',
      enabled: m.enabled !== false, supports_vision: !!m.supports_vision,
      reasoning: !!m.reasoning,
      sort_order: m.sort_order || 0, created_at: m.created_at || 0,
    })),
    workspaces: (S.settings.workspaces || []).map((w) => ({
      id: w.id, name: w.name, path: w.path, created_at: w.created_at || 0,
      last_used_at: w.last_used_at || 0,
    })),
    roles: (S.settings.roles || []).map((r) => ({
      id: r.id, name: r.name, prompt: r.prompt || '', description: r.description || '',
      builtin: !!r.builtin, sort_order: r.sort_order || 0, created_at: r.created_at || 0,
    })),
    active_model_id: S.settings.active_model_id,
    active_workspace_id: S.settings.active_workspace_id,
    active_role_id: S.settings.active_role_id,
    user_default_model_id: $('#user-default-model')?.value || S.settings.active_model_id,
    user_default_role_id: $('#user-default-role')?.value || S.settings.active_role_id,
    auto_approve: $('#cfg-auto').checked,
    connect_timeout_secs: Number($('#cfg-connect-timeout').value) || 30,
    stream_idle_timeout_secs: Number($('#cfg-idle-timeout').value) || 180,
    retry_max_attempts: Number($('#cfg-retry-attempts').value),
    retry_interval_secs: Number($('#cfg-retry-interval').value) || 5,
    max_tokens: Number($('#cfg-max-tokens').value) || 8192,
    proxy_url: $('#cfg-proxy-url')?.value || '',
    https_proxy: $('#cfg-https-proxy')?.value || '',
    compaction_enabled: $('#cfg-compaction').checked,
    compaction_threshold_ratio: Number($('#cfg-compaction-threshold').value) || 0.8,
    compaction_retain_ratio: Number($('#cfg-compaction-retain').value) || 0.16,
    memory_enabled: $('#cfg-memory').checked,
    embedding: collectEmbeddingConfig(),
    site_title: $('#cfg-site-title').value.trim() || 'rcode',
    site_icon: S.settings.site_icon || 'r',
  };
  try {
    await api('/api/settings', { method: 'PUT', body: JSON.stringify(patch) });
    // Login config lives in its own endpoint (secrets are never part of the
    // whole-settings payload). Save it in the same action so "保存配置" is the
    // single place an admin configures everything.
    await saveAuthSettings();
    $('#settings').classList.add('hidden');
    await loadConfig();
    await loadSessions();
    await loadTree();
    await loadCapabilities();
    applyAuthUI();
    appendNote('配置已保存，下一次提问起生效');
  } catch (err) {
    $('#cfg-status').textContent = `保存失败：${err.message}`;
  }
}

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

async function saveManagedCard(kind, idx) {
  const list = kind === 'mcp' ? S.managed.mcp : S.managed.skills;
  const item = list[idx];
  if (!item) return;
  if (!item.name || !item.name.trim()) {
    appendNote('名称不能为空', 'error');
    return;
  }
  try {
    await api(`/api/capabilities/${kind === 'mcp' ? 'mcp' : 'skills'}`, {
      method: 'POST',
      body: JSON.stringify(managedPayload(kind, item)),
    });
    if (kind === 'mcp') await loadManagedMcp(); else await loadManagedSkills();
    await loadCapabilities();
    appendNote('已保存为新版本');
  } catch (err) {
    appendNote(`保存失败：${err.message}`, 'error');
  }
}

/// Base path for a capability's version endpoints. Workspace entries live in
/// workspace.sqlite under /api/capabilities/workspace; global entries in
/// config.sqlite under /api/capabilities. Both expose the same version shape.
function versionBase(p) {
  const prefix = p.scope === 'workspace' ? '/api/capabilities/workspace' : '/api/capabilities';
  // The global settings list calls the skill kind "skill" (singular) while the
  // REST segment is "skills"; workspace lists already use the plural form.
  const seg = p.scope === 'workspace' ? p.kind : (p.kind === 'mcp' ? 'mcp' : 'skills');
  return `${prefix}/${seg}/${p.item.id}`;
}

async function openVersionPanel(kind, idx, scope = 'global') {
  const list = scope === 'workspace'
    ? ((S.workspaceCaps || {})[kind] || [])
    : (kind === 'mcp' ? S.managed.mcp : S.managed.skills);
  const item = list[idx];
  if (!item || !item.id) return;
  try {
    const p = { kind, item, scope };
    const r = await api(`${versionBase(p)}/versions`);
    S.versionPanel = { kind, item, scope, versions: r.versions || [] };
    renderVersionPanel();
  } catch (err) {
    appendNote(`读取版本历史失败：${err.message}`, 'error');
  }
}

function renderVersionPanel() {
  const el = $('#version-panel');
  if (!el) return;
  const p = S.versionPanel;
  if (!p) { el.innerHTML = ''; el.classList.add('hidden'); return; }
  el.classList.remove('hidden');
  el.innerHTML = `
    <div class="vp-head">
      <strong>${esc(p.item.name)} · 版本历史</strong>
      <button id="vp-close" class="icon-btn">✕</button>
    </div>
    <div class="vp-body">
      <div class="vp-list">
        ${p.versions.map((v) => `
          <div class="vp-row" data-version="${v.version}">
            <label title="基准"><input type="radio" name="vp-base" value="${v.version}" ${v.version === p.item.active_version ? 'checked' : ''} /></label>
            <label title="对比"><input type="radio" name="vp-compare" value="${v.version}" /></label>
            <div class="vp-meta">
              <strong>v${v.version}</strong>
              <span>${esc(v.note || '')}</span>
              <small>${esc(v.created_by || '')} · ${new Date(v.created_at).toLocaleString()}</small>
            </div>
            <div class="vp-acts">
              <button class="btn ghost small" data-act="preview" data-v="${v.version}">预览</button>
              <button class="btn ghost small" data-act="rollback" data-v="${v.version}">回滚</button>
            </div>
          </div>`).join('')}
      </div>
      <div class="vp-legend">
        <button class="btn ghost small" id="vp-diff">对比选中两个版本</button>
      </div>
      <div id="vp-diff-out" class="vp-diff"></div>
    </div>`;
  $('#vp-close').onclick = () => {
    S.versionPanel = null;
    renderVersionPanel();
  };
  el.querySelectorAll('[data-act=preview]').forEach((btn) => {
    btn.onclick = () => previewVersion(p, Number(btn.dataset.v));
  });
  el.querySelectorAll('[data-act=rollback]').forEach((btn) => {
    btn.onclick = async () => {
      const v = Number(btn.dataset.v);
      if (!confirm(`回滚到 v${v}？将创建一个指向该版本内容的新版本，历史保留`)) return;
      try {
        await api(`${versionBase(p)}/rollback`, {
          method: 'POST',
          body: JSON.stringify({ version: v }),
        });
        appendNote(`已回滚到 v${v}`);
        if (p.scope === 'workspace') {
          await loadWorkspaceCapabilities();
        } else if (p.kind === 'mcp') {
          await loadManagedMcp();
        } else {
          await loadManagedSkills();
        }
        await loadCapabilities();
        S.versionPanel = null;
        renderVersionPanel();
      } catch (err) {
        appendNote(`回滚失败：${err.message}`, 'error');
      }
    };
  });
  $('#vp-diff').onclick = () => diffVersions(p);
}

async function previewVersion(p, v) {
  try {
    const r = await api(`${versionBase(p)}/versions/${v}`);
    const el = $('#vp-diff-out');
    if (!el) return;
    if (p.kind === 'mcp') {
      el.innerHTML = `<h4>v${v} 配置</h4><pre>${esc(JSON.stringify(r.config || {}, null, 2))}</pre>`;
    } else {
      el.innerHTML = `<h4>v${v} SKILL.md</h4><pre>${esc(r.body || '')}</pre>`;
    }
  } catch (err) {
    appendNote(`读取版本失败：${err.message}`, 'error');
  }
}

async function diffVersions(p) {
  const base = document.querySelector('input[name=vp-base]:checked')?.value;
  const cmp = document.querySelector('input[name=vp-compare]:checked')?.value;
  if (!base || !cmp) {
    appendNote('请先选择基准和对比版本', 'error');
    return;
  }
  if (base === cmp) {
    appendNote('请选择两个不同的版本', 'error');
    return;
  }
  try {
    const [a, b] = await Promise.all([
      api(`${versionBase(p)}/versions/${base}`),
      api(`${versionBase(p)}/versions/${cmp}`),
    ]);
    const textA = p.kind === 'mcp' ? JSON.stringify(a.config || {}, null, 2) : (a.body || '');
    const textB = p.kind === 'mcp' ? JSON.stringify(b.config || {}, null, 2) : (b.body || '');
    const out = $('#vp-diff-out');
    if (!out) return;
    out.innerHTML = `
      <h4>v${base} → v${cmp}</h4>
      <div class="diff-view">${renderDiffHtml(textA, textB)}</div>`;
  } catch (err) {
    appendNote(`对比失败：${err.message}`, 'error');
  }
}

/// Minimal line-diff HTML: removals red, additions green, common lines dim.
function renderDiffHtml(textA, textB) {
  const a = String(textA || '').split('\n');
  const b = String(textB || '').split('\n');
  const maxLen = Math.max(a.length, b.length);
  const rows = [];
  for (let i = 0; i < maxLen; i++) {
    const la = a[i];
    const lb = b[i];
    if (la === lb) {
      rows.push(`<div class="diff-line same"><span class="ln">${i + 1}</span><span>${esc(la ?? '')}</span></div>`);
    } else {
      if (la !== undefined) rows.push(`<div class="diff-line del"><span class="ln">-${i + 1}</span><span>${esc(la)}</span></div>`);
      if (lb !== undefined) rows.push(`<div class="diff-line add"><span class="ln">+${i + 1}</span><span>${esc(lb)}</span></div>`);
    }
  }
  return rows.join('');
}
