'use strict';

/* app — entry point: one-time event binding + boot sequence. Loaded last so
   every function it references is already declared by the earlier files. */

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
  // Delegated because renderTree() rebuilds the rows on every expand/collapse.
  document.addEventListener('click', (e) => {
    const row = e.target.closest && e.target.closest('.tree-row');
    if (!row) return;
    if (row.dataset.dir) toggleTreeDir(row.dataset.path);
    else openFile(row.dataset.path, row);
  });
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
  $('#add-role').onclick = () => {
    if (!S.settings) return;
    const id = `r-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
    S.settings.roles.push({
      id, name: '新角色', prompt: '', description: '', builtin: false,
      sort_order: (S.settings.roles || []).length, created_at: 0,
    });
    renderSettingsList();
  };
  $('#reset-roles').onclick = async () => {
    try {
      await api('/api/roles/reset', { method: 'POST', body: '{}' });
      S.settings = await api('/api/settings');
      renderSettingsList();
      await loadConfig();
      appendNote('已恢复内置角色（自定义角色保留）');
    } catch (err) {
      appendNote(`恢复内置角色失败：${err.message}`, 'error');
    }
  };
  $('#role-select').onchange = async (e) => {
    const id = e.target.value;
    try {
      await api('/api/config', { method: 'PUT', body: JSON.stringify({ active_role_id: id }) });
      await loadConfig();
    } catch (err) {
      appendNote(`切换角色失败：${err.message}`, 'error');
    }
  };
  $('#btn-send').onclick = sendPrompt;
  $('#btn-cancel').onclick = cancelRun;
  $('#btn-export').onclick = exportSession;
  $('#btn-settings').onclick = openSettings;
  $('#btn-close-settings').onclick = () => $('#settings').classList.add('hidden');
  $('#btn-save-settings').onclick = saveSettings;
  $('#settings').onclick = (e) => { if (e.target.id === 'settings') $('#settings').classList.add('hidden'); };
  $('#prompt').onkeydown = (e) => {
    if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendPrompt(); }
  };
  $$('.tab').forEach((btn) => { btn.onclick = () => switchTab(btn.dataset.tab); });
  $$('.settings-tab').forEach((btn) => { btn.onclick = () => switchSettingsTab(btn.dataset.stab); });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') $('#settings').classList.add('hidden');
  });
}

async function init() {
  bindUI();
  bindSuggestions();
  bindLayout();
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
