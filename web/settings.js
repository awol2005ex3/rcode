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
        <label class="field wide" style="flex-direction:row;align-items:center;gap:8px;">
          <input type="checkbox" data-kind="model" data-idx="${i}" data-field="supports_vision"
            ${m.supports_vision ? 'checked' : ''} />
          <span>支持图片（多模态）— 关闭时附加的图片会被忽略并告警</span>
        </label>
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

  const roles = st.roles || [];
  $('#role-list').innerHTML = roles.map((r, i) => `
    <div class="settings-card ${r.id === st.active_role_id ? 'active' : ''}">
      <div class="sc-head">
        <button class="sc-current" data-kind="role" data-idx="${i}">
          ${r.id === st.active_role_id ? '● 当前角色' : '○ 设为当前'}</button>
        <span class="sc-meta">${r.builtin ? '内置' : '自定义'}</span>
        <button class="sc-del" data-kind="role" data-idx="${i}" title="删除角色">✕</button>
      </div>
      <div class="sc-grid">
        ${settingsField('role', i, 'name', '名称', r.name)}
        ${settingsField('role', i, 'description', '描述（Markdown）', r.description, { wide: true, textarea: true, rows: 2, placeholder: '一句话说明该角色用途，支持 Markdown' })}
        ${settingsField('role', i, 'prompt', '系统提示词', r.prompt, { wide: true, textarea: true, rows: 10, placeholder: '该角色的系统提示词' })}
      </div>
    </div>`).join('') || '<div class="pane-empty">暂无角色，点右上角新增</div>';

  $$('#model-list [data-field], #workspace-list [data-field], #role-list [data-field]').forEach((el) => {
    const apply = () => {
      const kind = el.dataset.kind;
      const list = kind === 'model' ? S.settings.models
        : kind === 'workspace' ? S.settings.workspaces
        : S.settings.roles;
      const item = list[Number(el.dataset.idx)];
      if (!item) return;
      // Checkboxes carry booleans via .checked; every other control is a string.
      item[el.dataset.field] = el.type === 'checkbox' ? el.checked : el.value;
    };
    el.oninput = apply;
    el.onchange = apply;
  });
  $$('.sc-current').forEach((btn) => {
    btn.onclick = () => {
      const kind = btn.dataset.kind;
      let list, key;
      if (kind === 'model') { list = S.settings.models; key = 'active_model_id'; }
      else if (kind === 'workspace') { list = S.settings.workspaces; key = 'active_workspace_id'; }
      else { list = S.settings.roles; key = 'active_role_id'; }
      const item = list[Number(btn.dataset.idx)];
      if (item) S.settings[key] = item.id;
      renderSettingsList();
    };
  });
  $$('.sc-del').forEach((btn) => {
    btn.onclick = () => {
      const kind = btn.dataset.kind;
      let list, key;
      if (kind === 'model') { list = S.settings.models; key = 'active_model_id'; }
      else if (kind === 'workspace') { list = S.settings.workspaces; key = 'active_workspace_id'; }
      else { list = S.settings.roles; key = 'active_role_id'; }
      const [gone] = list.splice(Number(btn.dataset.idx), 1);
      if (gone && S.settings[key] === gone.id) S.settings[key] = list[0]?.id || '';
      renderSettingsList();
    };
  });
  renderUserDefaults(st);
}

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
  };
  await api('/api/auth/settings', { method: 'PUT', body: JSON.stringify(patch) });
  $('#auth-admin-pass').value = '';
  await loadAuth();
}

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

async function openSettings() {
  if (!isAdmin()) return; // settings are admin-only; regular users never see them
  try {
    S.settings = await api('/api/settings');
    await loadAuthSettings();
    $('#cfg-auto').checked = !!S.settings.auto_approve;
    $('#cfg-connect-timeout').value = S.settings.connect_timeout_secs ?? 30;
    $('#cfg-idle-timeout').value = S.settings.stream_idle_timeout_secs ?? 90;
    $('#cfg-retry-attempts').value = S.settings.retry_max_attempts ?? 3;
    $('#cfg-retry-interval').value = S.settings.retry_interval_secs ?? 5;
    $('#cfg-proxy-url').value = S.settings.proxy_url || '';
    $('#cfg-https-proxy').value = S.settings.https_proxy || '';
    $('#cfg-compaction').checked = S.settings.compaction_enabled !== false;
    $('#cfg-compaction-threshold').value = S.settings.compaction_threshold_ratio ?? 0.8;
    $('#cfg-compaction-retain').value = S.settings.compaction_retain_ratio ?? 0.16;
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
    stream_idle_timeout_secs: Number($('#cfg-idle-timeout').value) || 90,
    retry_max_attempts: Number($('#cfg-retry-attempts').value),
    retry_interval_secs: Number($('#cfg-retry-interval').value) || 5,
    proxy_url: $('#cfg-proxy-url')?.value || '',
    https_proxy: $('#cfg-https-proxy')?.value || '',
    compaction_enabled: $('#cfg-compaction').checked,
    compaction_threshold_ratio: Number($('#cfg-compaction-threshold').value) || 0.8,
    compaction_retain_ratio: Number($('#cfg-compaction-retain').value) || 0.16,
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
