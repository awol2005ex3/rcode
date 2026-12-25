'use strict';

/* panels — inspector shell: tab visibility preference, the switchTab dispatch,
   the task-checklist pane and the change-record pane. The individual panes live
   in web/feature/panels/*.js; every file shares one global scope and is baked
   into the binary by src/server/api.rs — new files must be added there too. */

// ── task checklist pane ─────────────────────────────────────────
// A persistent inspector view of S.todos — the same state that feeds the
// in-transcript card, rendered with the shared core.js row markup so the
// two views always agree. Live-updates on every todo_update; no extra data.
function renderTodosPane() {
  const pane = $('#pane-todos');
  if (!pane) return;
  const list = Array.isArray(S.todos) ? S.todos : [];
  const badge = $('#badge-todos');
  if (badge) {
    const done = todoDoneCount(list);
    badge.textContent = list.length ? `${done}/${list.length}` : '0';
    // Highlight while work is still underway so the tab is easy to spot.
    badge.classList.toggle('badge-live', list.length > 0 && done < list.length);
  }
  if (!list.length) {
    pane.innerHTML = '<div class="pane-empty">还没有任务清单<br>Agent 规划多步任务时会出现在这里</div>';
    return;
  }
  const done = todoDoneCount(list);
  pane.innerHTML = `
    <div class="todo-card">
      <div class="todo-head">
        <span class="todo-title">任务清单</span>
        <span class="todo-progress">${done}/${list.length}</span>
      </div>
      <ul class="todo-list">${todoListHtml(list)}</ul>
    </div>`;
}

function renderChanges() {
  $('#badge-diffs').textContent = S.diffs.length;
  // Same lazy pattern as the timeline: a long session's replay adds one diff
  // card per file change, and rebuilding them while the pane is hidden is wasted
  // work. The badge above stays live; switchTab('changes') renders on show.
  if (S.tab !== 'changes') return;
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

// ── inspector tab visibility ───────────────────────────────────────────────
// The right-hand panel has seven tabs; the user can hide any of them from the
// tabs-bar dropdown (⋯ button). The preference is purely client-side and lives
// in localStorage, matching theme / layout persistence — it is available to
// every user, not just admins, because it is a page-level UI preference.
const TAB_VIS_KEY = 'rcode.tabs.visible';
const INSPECTOR_TABS = [
  { key: 'files', label: '文件' },
  { key: 'timeline', label: '时间线' },
  { key: 'changes', label: '变更' },
  { key: 'todos', label: '任务' },
  { key: 'git', label: 'Git' },
  { key: 'context', label: '统计' },
  { key: 'agents', label: '能力' },
  { key: 'memory', label: '记忆' },
  { key: 'bench', label: '评测' },
];

function defaultTabVisibility() {
  const map = {};
  INSPECTOR_TABS.forEach((t) => { map[t.key] = true; });
  return map;
}

function loadTabVisibility() {
  try {
    const saved = JSON.parse(localStorage.getItem(TAB_VIS_KEY) || '{}');
    const map = defaultTabVisibility();
    INSPECTOR_TABS.forEach((t) => {
      if (typeof saved[t.key] === 'boolean') map[t.key] = saved[t.key];
    });
    return map;
  } catch { return defaultTabVisibility(); }
}

function saveTabVisibility(map) {
  try { localStorage.setItem(TAB_VIS_KEY, JSON.stringify(map)); }
  catch { /* storage unavailable: preference won't persist */ }
}

// Apply the saved preference to the DOM: hide tabs that are turned off. If the
// currently active tab is hidden, fall back to the first visible one.
function applyTabVisibility() {
  const vis = loadTabVisibility();
  let active = S.tab;
  const visible = INSPECTOR_TABS.filter((t) => vis[t.key]);
  $$('.tab').forEach((btn) => {
    const key = btn.dataset.tab;
    btn.classList.toggle('hidden', !vis[key]);
  });
  // Keep a hidden active tab from leaving the panel blank.
  if (!vis[active]) active = visible.length ? visible[0].key : 'files';
  if (active !== S.tab) switchTab(active);
  return vis;
}

// Render the visibility switches inside the tabs-bar dropdown menu. This is a
// client-side UI preference, so it lives on the inspector itself (available to
// every user, including regular users who never see the admin settings modal).
function renderTabVisibilityMenu() {
  const menu = $('#tab-vis-menu');
  if (!menu) return;
  const vis = loadTabVisibility();
  menu.innerHTML = INSPECTOR_TABS.map((t) => `
    <label class="tabs-menu-item">
      <input type="checkbox" data-tab-vis="${t.key}" ${vis[t.key] ? 'checked' : ''} />
      <span>${esc(t.label)}</span>
    </label>`).join('');
  menu.querySelectorAll('input[data-tab-vis]').forEach((box) => {
    box.onchange = () => {
      const map = loadTabVisibility();
      // Keep at least one tab visible so the panel never ends up empty.
      if (!box.checked) {
        const visibleCount = Object.values(map).filter(Boolean).length;
        if (visibleCount <= 1) { box.checked = true; return; }
      }
      map[box.dataset.tabVis] = box.checked;
      saveTabVisibility(map);
      applyTabVisibility();
    };
  });
}

// Toggle the tabs-bar dropdown and close it on outside click / Escape.
function initTabVisibilityMenu() {
  const btn = $('#btn-tab-vis');
  const menu = $('#tab-vis-menu');
  if (!btn || !menu) return;
  btn.onclick = (e) => {
    e.stopPropagation();
    const opening = menu.classList.contains('hidden');
    if (opening) renderTabVisibilityMenu();
    menu.classList.toggle('hidden', !opening);
  };
  document.addEventListener('click', (e) => {
    if (!menu.classList.contains('hidden') && !menu.contains(e.target) && e.target !== btn) {
      menu.classList.add('hidden');
    }
  });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') menu.classList.add('hidden');
  });
}

// Every tab activation is idempotent and lazy: panes that are expensive to
// rebuild (timeline, changes) are refreshed on show instead of on every event,
// which is what keeps long replays cheap.
function switchTab(tab) {
  S.tab = tab;
  $$('.tab').forEach((b) => b.classList.toggle('active', b.dataset.tab === tab));
  $$('.pane').forEach((p) => p.classList.toggle('active', p.id === `pane-${tab}`));
  if (tab === 'todos') renderTodosPane();
  if (tab === 'agents') loadCapabilities();
  if (tab === 'context') loadContextStats();
  if (tab === 'git') loadGit();
  if (tab === 'memory') loadMemory();
  if (tab === 'bench') loadBench();
  // The timeline is only rebuilt lazily while hidden (see renderTimeline), so a
  // long session that just finished replaying has stale rows here. Refresh once
  // on show instead of paying for hundreds of rebuilds during load.
  if (tab === 'timeline') renderTimeline();
  if (tab === 'changes') renderChanges();
}
