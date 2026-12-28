'use strict';

/* settings — settings dialog shell: tab switching, the shared field builder,
   the general/misc form (openSettings / saveSettings) and the embedding block.
   The per-pane work lives next door: settings/list.js (model / workspace / role
   tables + popup editor), settings/auth.js (login tab + site icon),
   settings/capabilities.js (MCP / skills / grants) and settings/versions.js
   (version history panel). All files share the global scope; call order is
   resolved at runtime, so load order only has to keep core first. */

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

// Shared field builder for every editor (model / workspace / role / MCP / skill).
// The `data-kind` / `data-idx` / `data-field` triple is the binding contract:
// one handler can then write the value back by field name, whatever the control.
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

// ---- Memory embedding config (semantic retrieval) ----
// The embedding block edits `S.settings.embedding` in place; saveSettings()
// serialises it back via collectEmbeddingConfig(). Each model row edits the
// array directly, so the UI has no separate temp state to reconcile.

// Only the fields of the selected compaction mode stay visible, so the
// threshold pair and the growth-cadence pair never look like competing knobs.
function renderCompactionMode(mode) {
  const tiered = mode === 'tiered';
  const thresholdRow = $('#cfg-compaction-threshold-row');
  const tieredRow = $('#cfg-compaction-tiered-row');
  const tieredRow2 = $('#cfg-compaction-tiered-row2');
  if (thresholdRow) thresholdRow.style.display = tiered ? 'none' : '';
  if (tieredRow) tieredRow.style.display = tiered ? '' : 'none';
  if (tieredRow2) tieredRow2.style.display = tiered ? '' : 'none';
  const select = $('#cfg-compaction-mode');
  if (select && !select.dataset.compactionWired) {
    select.dataset.compactionWired = '1';
    select.onchange = () => renderCompactionMode(select.value);
  }
}

// Render the embedding model rows straight from S.settings.embedding and bind
// each input to the array item, so there is no separate form state to reconcile.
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

// Serialise the embedding block for the settings PUT. Copies are plain objects so
// the in-memory state is never aliased into the request payload.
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

// ---- Multi-ACP agent profiles ----
// ACP v1 has no standard "model" or "reasoning effort" field, so each profile
// supplies a model id + effort level and injects them into its start args and
// environment via `{model}` / `{effort}` placeholders. Profiles are stored as
// one JSON blob in the global config table (same pattern as embedding_config).

const ACP_EFFORT_OPTIONS = [
  ['', '默认（不传）'],
  ['off', '关闭思考 (off)'],
  ['low', '低 (low)'],
  ['medium', '中 (medium)'],
  ['high', '高 (high)'],
  ['xhigh', '极高 (xhigh)'],
];

// Older configs have only `acp_command` / `acp_args`; seed one profile so the
// UI always has something to edit and save.
function normalizeAcpSettings() {
  const s = S.settings;
  if (!s.acp_config || !Array.isArray(s.acp_config.agents) || !s.acp_config.agents.length) {
    s.acp_config = {
      enabled: !!s.acp_enabled,
      active_agent: 'default',
      agents: [{
        id: 'default', name: '默认 ACP', command: s.acp_command || '',
        args: Array.isArray(s.acp_args) ? s.acp_args.slice() : [],
        model: '', models: [], effort: '', env: [], mode: '',
        timeout_secs: Number(s.acp_timeout_secs) || 0,
      }],
    };
  }
  return s.acp_config;
}

// Compact master table for ACP profiles, same pattern as models/workspaces:
// one row per agent, details live in the shared #settings-editor popup.
function renderAcpList() {
  const acp = normalizeAcpSettings();
  $('#cfg-acp').checked = !!acp.enabled;
  const wrap = $('#acp-list');
  if (!wrap) return;
  wrap.innerHTML = acp.agents.length ? `
    <table class="settings-table">
      <thead><tr><th class="st-current"></th><th>名称</th><th>启动命令</th><th>模型</th><th>思考程度</th><th class="st-actions"></th></tr></thead>
      <tbody>${acp.agents.map((a, i) => {
        const isActive = a.id === acp.active_agent;
        return `
        <tr class="settings-row ${isActive ? 'active' : ''}" data-kind="acp" data-idx="${i}">
          <td class="st-current"><button class="sc-current" data-kind="acp" data-idx="${i}"
            title="${isActive ? '当前使用' : '设为当前'}">${isActive ? '● 当前' : '○ 设为当前'}</button></td>
          <td>${esc(a.name || '')}</td>
          <td class="st-mono st-ellipsis" title="${esc(a.command || '')}">${esc(a.command || '—')}</td>
          <td class="st-mono st-ellipsis" title="${esc(a.model || '')}">${esc(a.model || '默认')}</td>
          <td>${esc(a.effort || '默认')}</td>
          <td class="st-actions">${rowActions('acp', i, isActive)}</td>
        </tr>`;
      }).join('')}</tbody>
    </table>` : '<div class="pane-empty">暂无 ACP agent，点右上角新增</div>';
  bindSettingsRows('#acp-list', 'acp');
  // Reflect edits (add/delete/rename/active) in the topbar switcher right away.
  renderAcpSelect(acp, acp.agents.find((a) => a.id === acp.active_agent) || acp.agents[0]);
}

function collectAcpConfig() {
  const acp = normalizeAcpSettings();
  return {
    enabled: !!acp.enabled,
    active_agent: acp.active_agent || acp.agents[0]?.id || '',
    agents: acp.agents.map((a) => ({
      id: a.id,
      name: a.name || '',
      command: (a.command || '').trim(),
      args: (a.args || []).map((x) => String(x).trim()).filter(Boolean),
      model: (a.model || '').trim(),
      models: (a.models || []).map((x) => String(x).trim()).filter(Boolean),
      effort: a.effort || '',
      env: (a.env || []).map((x) => String(x).trim()).filter(Boolean),
      mode: (a.mode || '').trim(),
      timeout_secs: Math.max(0, Math.min(7200, Number(a.timeout_secs) || 0)),
    })),
  };
}

// Load the whole settings payload once, then fill every control from it. The
// compaction mode is applied last inside the pair so the conditional rows match
// the selected mode on first paint.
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
    const compactionMode = S.settings.compaction_mode || 'mask_summary';
    $('#cfg-compaction-mode').value = compactionMode;
    $('#cfg-compaction-nudge-min').value = S.settings.compact_nudge_min_usage ?? 0.45;
    $('#cfg-compaction-growth').value = S.settings.compact_nudge_growth_tokens ?? 50000;
    $('#cfg-compaction-emergency').value = S.settings.compact_emergency_usage ?? 0.75;
    $('#cfg-ccr-min-tokens').value = S.settings.ccr_min_tool_tokens ?? 4000;
    renderCompactionMode(compactionMode);
    $('#cfg-memory').checked = S.settings.memory_enabled !== false;
    $('#cfg-subagent').checked = !!S.settings.subagent_enabled;
    $('#cfg-subagent-depth').value = S.settings.subagent_max_depth ?? 1;
    $('#cfg-subagent-timeout').value = S.settings.subagent_timeout_secs ?? 600;
    $('#cfg-subagent-concurrency').value = S.settings.subagent_max_concurrency ?? 4;
    renderAcpList();
    $('#cfg-acp').onchange = () => {
      normalizeAcpSettings().enabled = $('#cfg-acp').checked;
    };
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

// One PUT carries the entire settings document (lists + limits + memory +
// embedding + site identity). Login secrets live on their own endpoint and are
// saved right after, so 保存配置 remains the single action an admin needs.
async function saveSettings() {
  if (!S.settings) return;
  const patch = {
    models: (S.settings.models || []).map((m) => ({
      id: m.id, name: m.name, provider: m.provider, model_id: m.model_id || '',
      // A cloned row has no key to send; "@<source id>" asks the server to copy
      // the stored key from the profile it was cloned from.
      base_url: m.base_url || '',
      api_key: m.api_key || (m.api_key_from ? `@${m.api_key_from}` : ''),
      enabled: m.enabled !== false, supports_vision: !!m.supports_vision,
      reasoning: !!m.reasoning,
      // Per-model call throttle (0 = unlimited); some endpoints reject bursts.
      min_interval_ms: Math.max(0, Math.round(Number(m.min_interval_ms) || 0)),
      rpm_per_min: Math.max(0, Number(m.rpm_per_min) || 0),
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
    compaction_mode: $('#cfg-compaction-mode').value || 'mask_summary',
    compact_nudge_min_usage: Number($('#cfg-compaction-nudge-min').value) || 0.45,
    compact_nudge_growth_tokens: Number($('#cfg-compaction-growth').value) || 50000,
    compact_emergency_usage: Number($('#cfg-compaction-emergency').value) || 0.75,
    ccr_min_tool_tokens: Number($('#cfg-ccr-min-tokens').value) || 4000,
    memory_enabled: $('#cfg-memory').checked,
    subagent_enabled: $('#cfg-subagent').checked,
    subagent_max_depth: Number($('#cfg-subagent-depth').value) || 0,
    subagent_timeout_secs: Number($('#cfg-subagent-timeout').value) || 600,
    subagent_max_concurrency: Number($('#cfg-subagent-concurrency').value) || 4,
    acp_config: collectAcpConfig(),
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
    // Re-read the settings so the ACP takeover button reflects what was just
    // saved (renderSessions reads S.settings to enable/disable it).
    try { S.settings = await api('/api/settings'); } catch (_) { /* keep the old copy */ }
    await loadSessions();
    await loadTree();
    await loadCapabilities();
    applyAuthUI();
    appendNote('配置已保存，下一次提问起生效');
  } catch (err) {
    $('#cfg-status').textContent = `保存失败：${err.message}`;
  }
}
