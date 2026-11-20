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
  // Upload input: hidden in index.html, opened by the files-pane toolbar button.
  // change fires once per selection; reassigning value lets the same file be
  // picked again after a successful upload.
  const uploadInput = $('#file-upload-input');
  if (uploadInput) {
    uploadInput.onchange = async () => {
      if (uploadInput.files && uploadInput.files.length) {
        await handleFileUpload(uploadInput.files);
      }
      uploadInput.value = '';
    };
  }
  // Delegated because renderTree() rebuilds the rows on every expand/collapse.
  document.addEventListener('click', (e) => {
    // Per-row actions sit inside the row; intercept them before the row's own
    // open/expand handler runs.
    const act = e.target.closest && e.target.closest('.t-act');
    if (act) {
      e.stopPropagation();
      const row = act.closest('.tree-row');
      if (!row || !row.dataset.path) return;
      if (act.classList.contains('t-dl')) downloadFile(row.dataset.path);
      else if (act.classList.contains('t-del')) deletePath(row.dataset.path, !!row.dataset.dir);
      return;
    }
    const row = e.target.closest && e.target.closest('.tree-row');
    if (!row) return;
    if (row.dataset.dir) toggleTreeDir(row.dataset.path);
    else openFile(row.dataset.path, row);
  });
  // Markdown tables carry an export button inside .md-table-wrap; delegated
  // for the same reason — streaming re-renders replace the button node.
  document.addEventListener('click', (e) => {
    const btn = e.target.closest && e.target.closest('.md-export');
    if (!btn) return;
    const table = btn.parentElement && btn.parentElement.querySelector('table');
    if (!table) return;
    if (exportMdTable(table) && btn.isConnected) {
      btn.textContent = '✓ 已导出';
      setTimeout(() => { if (btn.isConnected) btn.textContent = '📊 导出 Excel'; }, 1400);
    }
  });
  // Dragging a file row out of the tree carries its workspace-relative path,
  // so it can be dropped into the prompt box as an `@path` reference.
  document.addEventListener('dragstart', (e) => {
    const row = e.target.closest && e.target.closest('.tree-row');
    if (!row || row.dataset.dir || !row.dataset.path) return;
    e.dataTransfer.setData('application/x-rcode-path', row.dataset.path);
    e.dataTransfer.effectAllowed = 'copy';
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
  // Managed-capability add buttons: append a blank card to the relevant list
  // and switch to that tab so the admin can fill it in. Saving goes through
  // the dedicated endpoint (not the whole-settings 保存配置 footer).
  $('#add-mcp').onclick = () => {
    S.managed.mcp = S.managed.mcp || [];
    S.managed.mcp.push({
      id: '', name: '新 MCP', config: { command: '' }, enabled: true,
      active_version: 0, updated_at: 0, note: '',
    });
    renderMcpList();
  };
  $('#add-skill').onclick = () => {
    S.managed.skills = S.managed.skills || [];
    S.managed.skills.push({
      id: '', name: '新技能', path: '', description: '', enabled: true,
      active_version: 0, updated_at: 0, note: '',
    });
    renderSkillList();
  };
  const casTest = $('#btn-cas-test');
  if (casTest) casTest.onclick = async () => {
    const status = $('#cas-test-status');
    status.textContent = '测试中…';
    // Test uses the currently saved CAS config; remind admin to save first.
    try {
      const r = await api('/api/auth/cas/test', { method: 'POST', body: '{}' });
      status.textContent = r.note || 'CAS 可连接';
    } catch (err) {
      status.textContent = `失败：${err.message}`;
    }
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
  $('#model-select').onchange = async (e) => {
    if (!isAdmin()) return; // CAS users keep the admin-assigned default
    const id = e.target.value;
    try {
      await api('/api/config', { method: 'PUT', body: JSON.stringify({ active_model_id: id }) });
      await loadConfig();
      appendNote('已切换模型，下一次提问生效');
    } catch (err) {
      appendNote(`切换模型失败：${err.message}`, 'error');
    }
  };
  $('#role-select').onchange = async (e) => {
    if (!isAdmin()) return; // CAS users keep the admin-assigned default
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
  bindImageAttach();
  $('#btn-export').onclick = exportSession;
  $('#btn-settings').onclick = openSettings;
  $('#btn-theme').onclick = toggleTheme;
  // Sync the toggle glyph/title with the theme the head script already applied.
  applyTheme(currentTheme(), false);
  const logoutBtn = $('#btn-logout');
  if (logoutBtn) logoutBtn.onclick = adminLogout;
  $('#btn-close-settings').onclick = () => $('#settings').classList.add('hidden');
  $('#btn-save-settings').onclick = saveSettings;
  // No click-outside-to-close: accidental clicks on the backdrop would discard
  // an unsaved settings form. Close only via ✕ / Escape / successful save.
  $('#prompt').onkeydown = (e) => {
    if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendPrompt(); }
  };
  // Drag files from the OS file explorer into the prompt box to insert an
  // `@path` reference (workspace-relative when possible) so the agent knows
  // which files the task is about.
  bindPromptDrop();
  // File-preview selection → "@path:line" reference toolbar (see panels.js).
  bindPreviewSelectionGlobal();
  $$('.tab').forEach((btn) => { btn.onclick = () => switchTab(btn.dataset.tab); });
  $$('.settings-tab').forEach((btn) => { btn.onclick = () => switchSettingsTab(btn.dataset.stab); });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') $('#settings').classList.add('hidden');
  });
}

// ── drag-and-drop files into the prompt box ───────────────────────────────
// Turn a dropped OS file into an `@path` reference. Prefers the file's full
// local path (available in Electron/Chromium via `file.path`); when it falls
// inside the active workspace we emit the workspace-relative path so it works
// with the read tool (absolute paths are rejected server-side). Otherwise the
// absolute path is kept, and as a last resort just the file name.
function fileToRef(file) {
  const root = String(S.treeRoot || '').replace(/\\/g, '/').replace(/\/+$/, '');
  const abs = String(file.path || file.webkitRelativePath || '')
    .replace(/\\/g, '/').replace(/\/+$/, '');
  const name = String(file.name || '').replace(/\\/g, '/');
  if (root && abs && abs.toLowerCase() === root.toLowerCase()) {
    return `@${name}`;
  }
  if (root && abs && abs.toLowerCase().startsWith(root.toLowerCase() + '/')) {
    return `@${abs.slice(root.length + 1)}`;
  }
  if (abs) return `@${abs}`;
  return `@${name}`;
}

function bindPromptDrop() {
  const box = $('.composer-box');
  const prompt = $('#prompt');
  let depth = 0;
  const INTERNAL = 'application/x-rcode-path';
  const hasDrop = (e) => e.dataTransfer && (
    Array.from(e.dataTransfer.types || []).includes('Files') ||
    Array.from(e.dataTransfer.types || []).includes(INTERNAL)
  );
  box.addEventListener('dragenter', (e) => {
    if (!hasDrop(e)) return;
    e.preventDefault();
    depth++;
    box.classList.add('drop-target');
  });
  box.addEventListener('dragover', (e) => {
    if (!hasDrop(e)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'copy';
  });
  box.addEventListener('dragleave', () => {
    if (--depth <= 0) { depth = 0; box.classList.remove('drop-target'); }
  });
  box.addEventListener('drop', (e) => {
    if (!hasDrop(e)) return;
    e.preventDefault();
    depth = 0;
    box.classList.remove('drop-target');
    // Internal drag: a workspace file row carrying a relative path -> @path ref.
    const internal = e.dataTransfer.getData(INTERNAL);
    if (internal) {
      prompt.value = (prompt.value + (prompt.value.trim() ? '\n' : '') + `@${internal}`);
      prompt.focus();
      return;
    }
    // OS files: images become multimodal attachments, everything else an @path.
    const files = Array.from(e.dataTransfer.files || []).filter((f) => f);
    const imageFiles = files.filter((f) => f.type && f.type.startsWith('image/'));
    const otherFiles = files.filter((f) => !(f.type && f.type.startsWith('image/')));
    if (imageFiles.length) stageImages(imageFiles);
    if (otherFiles.length) {
      const refs = otherFiles.map(fileToRef).join('\n');
      prompt.value = (prompt.value + (prompt.value.trim() ? '\n' : '') + refs);
    }
    prompt.focus();
  });
}

async function init() {
  console.log('[AUTH-DBG] init start, url=', window.location.href);
  // CAS may append a one-shot ?ticket= to the root URL (service="/"). Hand it
  // to the backend exactly once before anything else; this redirects away.
  if (consumeCasTicket()) return;
  bindUI();
  bindSuggestions();
  bindLayout();
  // Identity first: when login is enabled, nothing else is fetched until the
  // user signs in. Regular users get a CAS entry point, admin a separate
  // password form — see login.js.
  await loadAuth();
  if (!authGate()) return;
  // Load frontend plugins early so their renderers are registered before the
  // SSE replay builds any tool cards. Any failure is isolated so the app still
  // boots with default tool-card rendering.
  try { await loadPlugins(); } catch (err) { console.warn('插件初始化失败：', err); }
  try {
    await loadConfig();
    await loadSessions();
    // Every identity, including a first-time CAS user, gets a default session.
    // create_session pins regular users to their locked /tmp/<user>/workspace
    // and claims ownership, so there is never a stray session in another dir.
    if (!S.sessions.length) await createSession();
    if (S.sessions.length) selectSession(S.sessions[0].id);
    await loadTree();
    await loadCapabilities();
  } catch (err) {
    $('#composer-hint').textContent = `初始化失败：${err.message}`;
    console.error(err);
  }
}

init();
