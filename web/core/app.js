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
  // Code blocks carry a copy button in .code-head; delegated because streaming
  // re-renders replace the node. Reads text off the sibling <code> so the
  // rendered HTML never becomes the clipboard content.
  document.addEventListener('click', async (e) => {
    const btn = e.target.closest && e.target.closest('.code-copy');
    if (!btn) return;
    const block = btn.closest('.code-block');
    const code = block && block.querySelector('pre code');
    if (!code) return;
    const text = code.textContent;
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) await navigator.clipboard.writeText(text);
      else {
        const ta = document.createElement('textarea');
        ta.value = text; ta.style.position = 'fixed'; ta.style.opacity = '0';
        document.body.appendChild(ta); ta.select(); document.execCommand('copy'); ta.remove();
      }
      if (btn.isConnected) { btn.textContent = '已复制'; btn.classList.add('copied'); }
      setTimeout(() => { if (btn.isConnected) { btn.textContent = '复制'; btn.classList.remove('copied'); } }, 1400);
    } catch (err) {
      if (btn.isConnected) { btn.textContent = '复制失败'; setTimeout(() => { if (btn.isConnected) btn.textContent = '复制'; }, 1400); }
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
  // ＋ 新增 buttons: append a blank in-memory item, then open the popup editor
  // focused on that row. Models/workspaces/roles stay dirty until the footer
  // 保存配置 submits; the editor just writes into the in-memory item.
  $('#add-model').onclick = () => {
    if (!S.settings) return;
    const id = `m-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
    S.settings.models.push({
      id, name: '新模型', provider: 'openai', model_id: '', base_url: '',
      api_key: '', api_key_set: false, api_key_masked: '', enabled: true,
      sort_order: S.settings.models.length, created_at: 0,
    });
    renderSettingsList();
    openSettingsEditor('model', S.settings.models.length - 1);
  };
  $('#add-workspace').onclick = () => {
    if (!S.settings) return;
    const id = `w-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
    S.settings.workspaces.push({
      id, name: '新工作区', path: '', created_at: 0, last_used_at: 0,
    });
    renderSettingsList();
    openSettingsEditor('workspace', S.settings.workspaces.length - 1);
  };
  $('#add-role').onclick = () => {
    if (!S.settings) return;
    const id = `r-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
    S.settings.roles.push({
      id, name: '新角色', prompt: '', description: '', builtin: false,
      sort_order: (S.settings.roles || []).length, created_at: 0,
    });
    renderSettingsList();
    openSettingsEditor('role', S.settings.roles.length - 1);
  };
  $('#add-acp').onclick = () => {
    if (!S.settings) return;
    const acp = normalizeAcpSettings();
    const id = `acp-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
    acp.agents.push({
      id, name: '新 ACP agent', command: '', args: [], model: '', models: [],
      effort: '', env: [], mode: '', timeout_secs: 0,
    });
    renderAcpList();
    openSettingsEditor('acp', acp.agents.length - 1);
  };
  // Managed-capability add buttons: append a blank item and open the editor,
  // which saves via the dedicated endpoint (not the whole-settings footer).
  $('#add-mcp').onclick = () => {
    S.managed.mcp = S.managed.mcp || [];
    S.managed.mcp.push({
      id: '', name: '新 MCP', config: { command: '' }, enabled: true,
      active_version: 0, updated_at: 0, note: '',
    });
    renderMcpList();
    openManagedEditor('mcp', S.managed.mcp.length - 1);
  };
  // Real import: ask for the SKILL.md path, POST it to the backend which reads
  // and parses the real frontmatter and lands it in SQLite in one shot. No
  // in-memory placeholder — the skill is persisted immediately and shows up in
  // the authorisation (授权) table right away.
  $('#add-skill').onclick = async () => {
    const p = prompt('输入技能目录路径（含 SKILL.md 的目录），例如 D:\\skills\\code-review：');
    if (p === null) return;
    const path = p.trim();
    if (!path) {
      appendNote('路径不能为空', 'error');
      return;
    }
    try {
      await api('/api/capabilities/skills', {
        method: 'POST',
        body: JSON.stringify({
          id: null, name: path, path, enabled: true, note: '导入',
        }),
      });
      await loadManagedSkills();
      appendNote('技能已导入并入库，可在「授权」里勾选给普通用户');
    } catch (err) {
      appendNote(`导入技能失败：${err.message}`, 'error');
    }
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
  const ldapTest = $('#btn-ldap-test');
  if (ldapTest) ldapTest.onclick = async () => {
    const status = $('#ldap-test-status');
    status.textContent = '测试中…';
    // Proves the directory is reachable on the wire (no bind). Save first.
    try {
      const r = await api('/api/auth/ldap/test', { method: 'POST', body: '{}' });
      status.textContent = r.note || 'LDAP 可连接';
    } catch (err) {
      status.textContent = `失败：${err.message}`;
    }
  };
  const oauth2Test = $('#btn-oauth2-test');
  if (oauth2Test) oauth2Test.onclick = async () => {
    const status = $('#oauth2-test-status');
    status.textContent = '测试中…';
    // Sends a dummy code to the token endpoint; a reachable provider will
    // reject the code (expected). Save first.
    try {
      const r = await api('/api/auth/oauth2/test', { method: 'POST', body: '{}' });
      status.textContent = r.note || 'OAuth2 可连接';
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
  initVoice();
  bindSessionSearch();
  $('#btn-export').onclick = exportSession;
  $('#btn-acp').onclick = acpTakeover;
  $('#btn-settings').onclick = openSettings;
  $('#btn-theme').onclick = toggleTheme;
  // Sync the toggle glyph/title with the theme the head script already applied.
  applyTheme(currentTheme(), false);
  const logoutBtn = $('#btn-logout');
  if (logoutBtn) logoutBtn.onclick = adminLogout;
  $('#btn-close-settings').onclick = () => $('#settings').classList.add('hidden');
  $('#btn-save-settings').onclick = saveSettings;
  // Popup editor buttons: Cancel/✕ discard nothing (inputs already wrote into
  // the in-memory item, so models/workspaces/roles keep the edits until the
  // footer 保存配置; MCP/Skills discard on cancel because the editor is the
  // only writer for those). Save routes to the correct save path by kind.
  $('#editor-close').onclick = closeSettingsEditor;
  $('#editor-cancel').onclick = closeSettingsEditor;
  $('#editor-save').onclick = () => {
    const ed = S.editing;
    if (!ed) return;
    if (ed.kind === 'mcp' || ed.kind === 'skill') saveManagedEditor();
    else saveSettingsEditor();
  };
  // No click-outside-to-close: accidental clicks on the backdrop would discard
  // an unsaved settings form. Close only via ✕ / Escape / successful save.
  $('#prompt').onkeydown = (e) => {
    if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendPrompt(); }
  };
  // Drag files from the OS file explorer into the prompt box to insert an
  // `@path` reference (workspace-relative when possible) so the agent knows
  // which files the task is about.
  bindPromptDrop();
  bindFileDrop();
  bindPanelToggles();
  bindPreviewSelectionGlobal();
  $$('.tab').forEach((btn) => { btn.onclick = () => switchTab(btn.dataset.tab); });
  initTabVisibilityMenu();
  $$('.settings-tab').forEach((btn) => { btn.onclick = () => switchSettingsTab(btn.dataset.stab); });
  document.addEventListener('keydown', (e) => {
    if (e.key !== 'Escape') return;
    // Popup editor sits above the settings modal; Escape closes the topmost
    // layer only so a stray Escape doesn't also discard the whole settings form.
    const ed = $('#settings-editor');
    if (ed && !ed.classList.contains('hidden')) { closeSettingsEditor(); return; }
    $('#settings').classList.add('hidden');
  });
}

// ── drag-and-drop files into the prompt box ───────────────────────────────
// Turn a dropped OS file into an `@path` reference. Prefers the file's full
// path (available in Electron/Chromium via `file.path`); when it falls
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
  box.addEventListener('dragleave', (e) => {
    // Only decrement if leaving the box itself
    if (!e.target.closest('.composer-box')) return;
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


// ── drag-and-drop files into the files pane (upload to workspace) ──────────
// Drops onto the files pane upload files/directories into the workspace
// at the current upload target directory, preserving the directory structure.
function bindFileDrop() {
  const zone = document.querySelector('#pane-files');
  if (!zone) return;
  let depth = 0;
  const hasDrop = (e) => e.dataTransfer && Array.from(e.dataTransfer.types || []).includes('Files');
  zone.addEventListener('dragenter', (e) => {
    if (!hasDrop(e)) return;
    e.preventDefault();
    depth++;
    zone.classList.add('drag-over');
  });
  zone.addEventListener('dragover', (e) => {
    if (!hasDrop(e)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'copy';
  });
  zone.addEventListener('dragleave', (e) => {
    // Only decrement if leaving the zone itself
    if (!e.target.closest('#pane-files')) return;
    if (--depth <= 0) { depth = 0; zone.classList.remove('drag-over'); }
  });
  zone.addEventListener('drop', (e) => {
    if (!hasDrop(e)) return;
    e.preventDefault();
    depth = 0;
    zone.classList.remove('drag-over');
    const items = Array.from(e.dataTransfer.items || []).filter((it) => it.kind === 'file');
    if (!items.length) return;
    if (typeof flattenDroppedItems === 'function' && typeof handleDropUpload === 'function') {
      flattenDroppedItems(items).then((flattened) => handleDropUpload(flattened));
    }
  });
}

// ── mobile panel toggles ───────────────────────────────────────────────────
// On small screens the sidebar and inspector become slide-in overlays.
// These buttons toggle them open/closed; the backdrop closes both.
function bindPanelToggles() {
  const sidebar = $('.sidebar');
  const inspector = $('.inspector');
  const backdrop = $('#panel-backdrop');
  const toggleSidebar = $('#toggle-sidebar');
  const toggleInspector = $('#toggle-inspector');
  if (!sidebar || !inspector || !backdrop) return;

  const closeAll = () => {
    sidebar.classList.remove('open');
    inspector.classList.remove('open');
    backdrop.style.display = 'none';
  };

  if (toggleSidebar) {
    toggleSidebar.onclick = (e) => {
      e.stopPropagation();
      const willOpen = !sidebar.classList.contains('open');
      closeAll();
      if (willOpen) {
        sidebar.classList.add('open');
        backdrop.style.display = 'block';
      }
    };
  }
  if (toggleInspector) {
    toggleInspector.onclick = (e) => {
      e.stopPropagation();
      const willOpen = !inspector.classList.contains('open');
      closeAll();
      if (willOpen) {
        inspector.classList.add('open');
        backdrop.style.display = 'block';
      }
    };
  }
  backdrop.onclick = closeAll;

  // Close panels when switching to desktop width (resize listener).
  window.addEventListener('resize', () => {
    if (window.innerWidth > 600) closeAll();
  });
}

// ── global drag-and-drop overlay ───────────────────────────────────────────
// Shows a full-screen overlay when files are dragged over the app, so drops
// work regardless of which tab is active.
function bindGlobalDropOverlay() {
  let depth = 0;
  let isActive = false;
  const overlay = document.createElement('div');
  overlay.id = 'global-drop-overlay';
  overlay.innerHTML = '<div class="drop-hint">释放以上传到工作区</div>';
  overlay.style.display = 'none';
  document.body.appendChild(overlay);

  // Ensure overlay is hidden on page load (in case of any race conditions)
  overlay.style.display = 'none';

  const hasDrop = (e) => e.dataTransfer && Array.from(e.dataTransfer.types || []).includes('Files');

  const showOverlay = () => {
    if (depth > 0) {
      isActive = true;
      overlay.style.display = 'flex';
    }
  };
  const hideOverlay = () => {
    depth = 0;
    isActive = false;
    overlay.style.display = 'none';
  };

  // Only respond to actual file drags, not other drag types
  document.addEventListener('dragenter', (e) => {
    if (!hasDrop(e)) return;
    e.preventDefault();
    depth++;
    showOverlay();
  });
  document.addEventListener('dragover', (e) => {
    if (!hasDrop(e)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'copy';
  });
  document.addEventListener('dragleave', (e) => {
    if (!hasDrop(e)) return;
    depth--;
    if (depth <= 0) {
      depth = 0;
      isActive = false;
      overlay.style.display = 'none';
    }
  });
  // dragend fires when the drag operation completes (regardless of drop target)
  document.addEventListener('dragend', () => {
    depth = 0;
    isActive = false;
    overlay.style.display = 'none';
  });
  document.addEventListener('drop', (e) => {
    if (!hasDrop(e)) return;
    e.preventDefault();
    depth = 0;
    isActive = false;
    overlay.style.display = 'none';
    const items = Array.from(e.dataTransfer.items || []).filter((it) => it.kind === 'file');
    if (!items.length) return;
    if (typeof flattenDroppedItems === 'function' && typeof handleDropUpload === 'function') {
      flattenDroppedItems(items).then((flattened) => handleDropUpload(flattened));
    }
  });

  // Click on overlay cancels the drop and hides it
  overlay.addEventListener('click', () => {
    depth = 0;
    isActive = false;
    overlay.style.display = 'none';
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
  bindFileDrop();
  bindGlobalDropOverlay();
  // Apply the saved inspector-tab visibility before any session is selected so
  // hidden tabs never flash in during replay (and an active hidden tab is
  // corrected to the first visible one).
  applyTabVisibility();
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
    // The ACP takeover button's enabled state depends on admin settings, so
    // read them before the session list renders (renderSessions reads
    // S.settings). The endpoint is readable by every identity; only writing
    // is admin-only.
    try { S.settings = await api('/api/settings'); } catch (_) { S.settings = null; }
    await loadSessions();
    // Every identity, including a first-time CAS user, gets a default session.
    // create_session pins regular users to their locked /tmp/<user>/workspace
    // and claims ownership, so there is never a stray session in another dir.
    if (!S.sessions.length) await createSession();
    // Reopen on the active (most-recently-used) workspace's latest session.
    // Don't just grab S.sessions[0] — the flat list is ordered by created_at
    // DESC across *all* workspaces, so its head can belong to a different
    // workspace than active_workspace_id and would re-activate the wrong one.
    const target = activeSessionId();
    if (target) selectSession(target);
    await loadTree();
    await loadCapabilities();
  } catch (err) {
    $('#composer-hint').textContent = `初始化失败：${err.message}`;
    console.error(err);
  }
}

init();
