'use strict';

/* panels — right-hand inspector panes: tool timeline, change records,
   workspace file tree (lazy per-directory expansion, rendered into both the
   sidebar and the files pane) and the .agents capabilities report. */

/// Short single-line preview for a trace entry, mirroring dsh's one-line ledger.
function traceSub(item) {
  switch (item.kind) {
    case 'user': return (item.text || '').replace(/\s+/g, ' ').slice(0, 120);
    case 'assistant': return (item.text || '').replace(/\s+/g, ' ').slice(0, 120) || '（生成中…）';
    case 'thinking': return (item.text || '').replace(/\s+/g, ' ').slice(0, 120) || '（思考中…）';
    case 'tool': return argSummary(item.name, item.args);
    default: return item.text || '';
  }
}

/// Wall-clock start / end labels + duration for the expandable row body.
function traceTimes(item) {
  const start = item.startedAt ? fmtTime(item.startedAt) : '';
  const end = item.endedAt ? fmtTime(item.endedAt) : '';
  const dur = item.duration > 0 ? fmtMs(item.duration) : (item.endedAt ? '' : '进行中');
  return { start, end, dur };
}

/// Inner HTML of the expandable body: start/end wall-clock, duration, then the
/// full content (full text for user / assistant / thinking / context, args +
/// output for tools). Split out so a streaming row can patch just its detail
/// without rebuilding the whole pane.
function traceDetailInner(item) {
  const t = traceTimes(item);
  let content = '';
  if (item.kind === 'tool') {
    content = `<div class="tl-label">参数</div><pre>${esc(JSON.stringify(item.args ?? {}, null, 2))}</pre>` +
      `<div class="tl-label">输出</div><pre>${esc(item.text || '（暂无输出）')}</pre>`;
  } else if (item.text) {
    content = `<div class="tl-text">${item.kind === 'assistant' ? md(item.text) : esc(item.text)}</div>`;
  } else {
    content = `<div class="tl-label">${item.endedAt ? '（无内容）' : '（进行中…）'}</div>`;
  }
  return `<div class="tl-meta">
    ${t.start ? `<span>开始 ${t.start}</span>` : ''}
    ${t.end ? `<span>结束 ${t.end}</span>` : ''}
    ${t.dur ? `<span>${t.dur}</span>` : ''}
  </div>${content}`;
}

function traceDetail(item) {
  return `<div class="tl-body-detail">${traceDetailInner(item)}</div>`;
}

/// Patch one streaming trace row in place. Re-rendering the whole pane on every
/// delta replaces the row node between mousedown and mouseup, which swallows the
/// click (so the row "can't be expanded") and resets scroll. Only message_delta
/// and thinking_delta use this; structural changes still go through
/// scheduleTimeline() -> renderTimeline().
function refreshTraceRow(entry) {
  if (!entry) return;
  const pane = $('#pane-timeline');
  if (!pane) return;
  const row = pane.querySelector(`.tl-item[data-i="${entry.order - 1}"]`);
  if (!row) return;
  const meta = TRACE_KIND[entry.kind] || TRACE_KIND.context;
  const sub = row.querySelector('.tl-sub');
  if (sub) sub.textContent = traceSub(entry);
  const kind = row.querySelector('.tl-kind');
  if (kind) kind.textContent = meta.label;
  const detail = row.querySelector('.tl-body-detail');
  if (detail) detail.innerHTML = traceDetailInner(entry);
}

function traceGlyph(item) {
  switch (item.kind) {
    case 'user': return '&#9671;';
    case 'assistant': return '&#9679;';
    case 'thinking': return '&#9678;';
    case 'tool': return esc(glyph(item.name));
    default: return '&#8943;';
  }
}

function renderTimeline() {
  const pane = $('#pane-timeline');
  if (!pane) return;
  // Keep the badge count honest even while the pane is hidden.
  $('#badge-tools').textContent = S.tools.length;
  // The timeline pane is display:none unless it is the active tab. A historical
  // replay fires a full O(N) rebuild per tool event; on a few-hundred-step
  // session that is hundreds of rebuilds of a growing list nobody is watching.
  // Skip while hidden — switchTab('timeline') re-renders once when it is shown.
  if (S.tab !== 'timeline') return;
  const trace = S.trace;
  if (!trace.length) {
    pane.innerHTML = '<div class="pane-empty">还没有轨迹<br>发送一条任务后，这里会按序记录每一步</div>';
    S.traceRendered = 0;
    return;
  }

  // Incremental append: once the pane is built, later steps only add their row
  // and refresh the head strip / legend in place. Rebuilding every row on each
  // tool event during replay was O(N) per event (O(N²) overall) and is what
  // froze the page on long sessions; streaming rows still patch their detail
  // via refreshTraceRow(), so nothing else needs a rebuild.
  if (S.traceRendered != null && S.traceRendered > 0 && S.traceRendered <= trace.length
      && pane.querySelector('.tl-item')) {
    for (let i = S.traceRendered; i < trace.length; i++) {
      pane.insertAdjacentHTML('beforeend', traceRow(trace[i], false));
    }
    S.traceRendered = trace.length;
    refreshTimelineHead(pane, trace);
    followTimeline(pane);
    return;
  }

  // Density strip — one colored segment per entry, colored by kind, with run
  // state layered on (amber = running / awaiting approval, red = error).
  const strip = `<div class="tl-strip" title="本轮轨迹概览">` +
    trace.map((item, i) => {
      const err = item.kind === 'tool' && item.state === 'err';
      const busy = item.kind === 'tool' && (item.state === 'wait' || item.state === 'run');
      const cls = `tl-seg k-${TRACE_KIND[item.kind].cls}${err ? ' err' : busy ? ' run' : ''}`;
      return `<span class="${cls}" data-i="${i}" title="#${item.order} ${TRACE_KIND[item.kind].label}"></span>`;
    }).join('') + `</div>`;

  // Legend mirrors the kinds actually present, so the strip is self-explanatory.
  const present = new Set(trace.map((t) => t.kind));
  const legend = `<div class="tl-legend">` +
    Object.entries(TRACE_KIND).filter(([k]) => present.has(k))
      .map(([k, v]) => `<span class="tl-key"><i class="k-${v.cls}"></i>${v.label}</span>`).join('') +
    `</div>`;

  // Full rebuild, restoring which rows the user had expanded. During streaming
  // only the expanded row's detail changes, so this stays cheap and keeps the
  // open state stable instead of collapsing it on every delta.
  const openIdx = new Set(
    Array.from(pane.querySelectorAll('.tl-item.open')).map((el) => el.dataset.i));
  pane.innerHTML = `<div class="tl-head">${strip}${legend}</div>` +
    `<div class="pane-title">本轮轨迹 · ${trace.length} 步 · 点击行查看时间与内容</div>` +
    trace.map((item) => traceRow(item, openIdx.has(String(item.order - 1)))).join('');
  S.traceRendered = trace.length;
  bindTimeline(pane);
  followTimeline(pane);
}

/// In-place refresh of the head strip + legend + step count after appending rows.
/// The strip is O(N) string building per call but touches only a small DOM
/// subtree (no per-row reflow), so it stays cheap next to the row append above.
function refreshTimelineHead(pane, trace) {
  const head = pane.querySelector('.tl-head');
  if (!head) return;
  const strip = `<div class="tl-strip" title="本轮轨迹概览">` +
    trace.map((item, i) => {
      const err = item.kind === 'tool' && item.state === 'err';
      const busy = item.kind === 'tool' && (item.state === 'wait' || item.state === 'run');
      const cls = `tl-seg k-${TRACE_KIND[item.kind].cls}${err ? ' err' : busy ? ' run' : ''}`;
      return `<span class="${cls}" data-i="${i}" title="#${item.order} ${TRACE_KIND[item.kind].label}"></span>`;
    }).join('') + `</div>`;
  const present = new Set(trace.map((t) => t.kind));
  const legend = `<div class="tl-legend">` +
    Object.entries(TRACE_KIND).filter(([k]) => present.has(k))
      .map(([k, v]) => `<span class="tl-key"><i class="k-${v.cls}"></i>${v.label}</span>`).join('') +
    `</div>`;
  head.innerHTML = strip + legend;
  const title = pane.querySelector('.pane-title');
  if (title) title.textContent = `本轮轨迹 · ${trace.length} 步 · 点击行查看时间与内容`;
}

/// One ledger row: a fixed header (glyph / kind / name / duration / state) plus
/// an expandable detail body (start·end·duration + full content). `open` keeps
/// the expanded state across re-renders.
function traceRow(item, open) {
  const meta = TRACE_KIND[item.kind] || TRACE_KIND.context;
  const state = item.kind === 'tool' ? (item.state || 'run') : (item.endedAt ? 'done' : 'live');
  const dur = item.duration > 0 ? fmtMs(item.duration) : '';
  const stateGlyph = item.kind === 'tool'
    ? ({ run: '◌', ok: '✓', err: '✕', wait: '⏸' }[state] || '◌')
    : (state === 'live' ? '●' : '');
  return `
    <div class="tl-item k-${meta.cls}${open ? ' open' : ''}" data-i="${item.order - 1}">
      <div class="tl-row">
        <span class="tl-glyph">${traceGlyph(item)}</span>
        <span class="tl-body">
          <span class="tl-line">
            <span class="tl-kind">${meta.label}</span>
            ${item.kind === 'tool' ? `<span class="tl-name">${esc(item.name || '')}</span>` : ''}
            ${dur ? `<span class="tl-ms">${dur}</span>` : ''}
          </span>
          <span class="tl-sub">${esc(traceSub(item))}</span>
        </span>
        <span class="tl-state ${state}">${stateGlyph}</span>
      </div>
      ${traceDetail(item)}
    </div>`;
}

/// One delegated click handler on the pane toggles a row's detail open/closed.
/// Delegation survives the re-renders during streaming; the strip segments also
/// open (and scroll to) their row.
let timelineBound = false;
function bindTimeline(pane) {
  if (timelineBound) return;
  timelineBound = true;
  pane.addEventListener('click', (e) => {
    const row = e.target.closest('.tl-item');
    if (row) { row.classList.toggle('open'); return; }
    const seg = e.target.closest('.tl-seg');
    if (!seg || seg.dataset.i == null) return;
    const target = pane.querySelector(`.tl-item[data-i="${seg.dataset.i}"]`);
    if (target) {
      target.classList.add('open');
      target.scrollIntoView({ behavior: 'smooth', block: 'center' });
    }
  });
}

/// Keep the newest row in view while streaming, but never fight the user:
/// only auto-scroll when the pane is already near the bottom.
function followTimeline(pane) {
  if (S.tab !== 'timeline') return;
  const nearBottom = pane.scrollHeight - pane.scrollTop - pane.clientHeight < 90;
  if (nearBottom) pane.scrollTop = pane.scrollHeight;
}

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
    // Per-row actions (download for files, delete for both) live inside the row
    // so hovering reveals them. Their clicks are handled via delegation in app.js
    // and must stopPropagation so they don't trigger open/expand.
    const actions = `<span class="t-actions">` +
      (isDir ? '' : `<span class="t-act t-dl" title="下载">⬇</span>`) +
      `<span class="t-act t-del" title="删除">✕</span>` +
      `</span>`;
    let html = `
    <div class="${cls}" data-path="${esc(i.path)}" data-dir="${isDir ? '1' : ''}" data-name="${esc(i.name)}"${isDir ? '' : ' draggable="true"'} style="padding-left:${6 + depth * 12}px">
      <span class="t-glyph">${glyph}</span><span class="t-name">${esc(i.name)}</span>${actions}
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
  const pane = $('#pane-tree');
  if (pane) pane.innerHTML = html;
}

async function toggleTreeDir(path) {
  // Selecting a directory sets it as the upload / new-folder target.
  S.uploadDir = path;
  renderUploadTarget();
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
    S.uploadDir = ''; // refresh / workspace switch resets the upload target to root
    S.currentPreviewRef = null;
    revokePreviewImage();
    const pane = $('#pane-files');
    if (pane) pane.innerHTML = `<div class="pane-title">${esc(S.treeRoot)}</div>
      <div class="file-tools">
        <button id="btn-upload-file" class="btn ghost small" title="上传文件到目标目录（大文件自动分片）">⬆ 上传</button>
        <button id="btn-new-dir" class="btn ghost small" title="在目标目录下新建文件夹">＋ 文件夹</button>
        <button id="btn-refresh-tree" class="btn ghost small" title="刷新文件树">⟳</button>
      </div>
      <div class="upload-target" id="upload-target"></div>
      <div id="upload-progress" class="upload-progress hidden"></div>
      <div class="drop-hint">释放以上传到工作区</div>
      <div id="pane-tree"></div>
      <div class="file-preview" id="file-preview"><div class="fp-path">点击任意文件预览内容</div></div>`;
    const up = $('#btn-upload-file');
    if (up) up.onclick = () => $('#file-upload-input').click();
    const nd = $('#btn-new-dir');
    if (nd) nd.onclick = promptNewDir;
    const rt = $('#btn-refresh-tree');
    if (rt) rt.onclick = loadTree;
    renderUploadTarget();
    renderTree();
  } catch (err) {
    const msg = `<div class="pane-empty">${esc(err.message)}</div>`;
    const pane = $('#pane-tree');
    if (pane) pane.innerHTML = msg;
  }
}

/// Show where the next upload / new folder will land. Clicking a directory row
/// sets it; the ✕ returns to the workspace root.
function renderUploadTarget() {
  const el = $('#upload-target');
  if (!el) return;
  const dir = S.uploadDir || '';
  el.innerHTML = dir
    ? `上传到：<code>${esc(dir)}</code> <span class="ut-clear" title="改回根目录">✕</span>`
    : `上传到：<code>/</code>（工作区根目录，点击目录行可切换）`;
  const clear = el.querySelector('.ut-clear');
  if (clear) clear.onclick = () => { S.uploadDir = ''; renderUploadTarget(); renderTree(); };
}

/// The directory an upload / mkdir should target. Selecting a file uses its
/// parent directory, so uploading after clicking a nested file still lands
/// beside it rather than silently at the root.
function currentUploadDir() {
  const dir = S.uploadDir || '';
  if (dir) return dir;
  const sel = S.selectedFile || '';
  if (!sel) return '';
  const slash = sel.lastIndexOf('/');
  return slash >= 0 ? sel.slice(0, slash) : '';
}

const IMAGE_PREVIEW_EXT = /\.(png|jpe?g|gif|webp|svg|bmp|ico|avif)$/i;

/// Release the blob URL behind an image preview so clicking through a folder of
/// images doesn't pile up object URLs for the lifetime of the page.
function revokePreviewImage() {
  if (S.previewImageUrl) {
    URL.revokeObjectURL(S.previewImageUrl);
    S.previewImageUrl = null;
  }
}

async function openFile(path, row) {
  // A workspace-relative reference keeps the line-selection toolbar working.
  const root = String(S.treeRoot || '').replace(/\\/g, '/').replace(/\/+$/, '');
  const abs = String(path || '').replace(/\\/g, '/').replace(/\/+$/, '');
  const ref = root && abs.toLowerCase().startsWith(root.toLowerCase() + '/')
    ? abs.slice(root.length + 1) : (abs || null);

  S.selectedFile = path;
  $$('.tree-row').forEach((el) => el.classList.toggle('selected', el.dataset.path === path));
  const preview = $('#file-preview');
  revokePreviewImage();

  if (IMAGE_PREVIEW_EXT.test(path)) {
    S.currentPreviewRef = null; // images have no line numbers to reference
    try {
      // The download endpoint sets Content-Disposition: attachment, so read the
      // bytes and hand the browser a blob URL instead of using it as <img src>.
      const res = await fetch(`/api/workspace/download?path=${encodeURIComponent(path)}`);
      if (res.status === 401) { handleUnauthorized(); return; }
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      S.previewImageUrl = url;
      if (preview) {
        preview.innerHTML = `<div class="fp-path">${esc(path)} · ${blob.size} B · 点击查看原图</div>`
          + `<a class="fp-image-link" href="${esc(url)}" target="_blank" rel="noopener"><img class="fp-image" src="${esc(url)}" alt="${esc(path)}" /></a>`;
      }
    } catch (err) {
      if (preview) preview.innerHTML = `<div class="fp-path">图片预览失败：${esc(err.message)}</div>`;
    }
    return;
  }

  try {
    const data = await api(`/api/workspace/file?path=${encodeURIComponent(path)}`);
    if (preview) {
      const lines = String(data.content).split('\n');
      // Render as a line-numbered grid so the selection toolbar can compute
      // which line range the user selected (row index = DOM position).
      const body = lines.map((l, i) =>
        `<div class="fp-line" data-ln="${i + 1}"><span class="fp-ln">${i + 1}</span><span class="fp-tx">${esc(l) || ' '}</span></div>`
      ).join('');
      preview.innerHTML = `<div class="fp-path">${esc(data.path)} · ${data.size} B</div><div class="fp-code">${body}</div>`;
      S.currentPreviewRef = ref;
    }
    if (row && !$('#pane-files').contains(row)) switchTab('files');
  } catch (err) {
    S.currentPreviewRef = null;
    const preview = $('#file-preview');
    if (preview) preview.innerHTML = `<div class="fp-path">读取失败：${esc(err.message)}</div>`;
  }
}

// ── preview selection → composer reference ─────────────────────────────────
// Mirrors dsh-file-extra's document-preview selection toolbar: select lines in
// the file preview, a floating bar offers to reference them in the prompt box.
// The inserted text is a plain `@path:start-end` reference plus the selected
// snippet in a fenced code block — no screenshots, no clipboard writes.

/// Guess a fenced-code language tag from a workspace-relative path extension.
function codeLangForPath(path) {
  const ext = String(path || '').split('.').pop().toLowerCase();
  const map = {
    rs: 'rust', js: 'javascript', ts: 'typescript', py: 'python', go: 'go',
    java: 'java', c: 'c', h: 'c', cpp: 'cpp', hpp: 'cpp', cs: 'csharp',
    rb: 'ruby', php: 'php', sh: 'bash', ps1: 'powershell', json: 'json',
    yaml: 'yaml', yml: 'yaml', toml: 'toml', md: 'markdown', html: 'html',
    css: 'css', sql: 'sql', txt: '',
  };
  return Object.prototype.hasOwnProperty.call(map, ext) ? map[ext] : '';
}

const PREVIEW_TOOLBAR_ID = 'preview-sel-toolbar';
const PREVIEW_SNIPPET_MAX_LINES = 80;

/// Ensure the floating toolbar exists and return it (hidden by default).
function previewToolbar() {
  let bar = document.getElementById(PREVIEW_TOOLBAR_ID);
  if (!bar) {
    bar = document.createElement('div');
    bar.id = PREVIEW_TOOLBAR_ID;
    bar.className = 'preview-sel-toolbar';
    bar.style.display = 'none';
    const btn = document.createElement('button');
    btn.className = 'preview-sel-btn';
    btn.type = 'button';
    btn.textContent = '引用到提问框';
    btn.onclick = (e) => {
      e.preventDefault();
      e.stopPropagation();
      const info = currentPreviewSelection;
      hidePreviewToolbar();
      if (info) insertPreviewRef(info);
    };
    bar.appendChild(btn);
    document.body.appendChild(bar);
  }
  return bar;
}

function hidePreviewToolbar() {
  const bar = document.getElementById(PREVIEW_TOOLBAR_ID);
  if (bar) bar.style.display = 'none';
}

let currentPreviewSelection = null;

/// Read the active selection; when it spans whole line(s) inside the preview
/// code area, record { ref, start, end, snippet } and show the toolbar.
function updatePreviewSelection() {
  const sel = document.getSelection();
  const preview = $('#file-preview');
  const bar = previewToolbar();
  currentPreviewSelection = null;
  if (!sel || sel.isCollapsed || !preview || !S.currentPreviewRef) {
    bar.style.display = 'none';
    return;
  }
  // Both endpoints must sit inside the preview pane (dragged selections can
  // anchor outside; require anchor and focus both within for a clean range).
  if (!preview.contains(sel.anchorNode) || !preview.contains(sel.focusNode)) {
    bar.style.display = 'none';
    return;
  }
  const code = preview.querySelector('.fp-code');
  if (!code) { bar.style.display = 'none'; return; }
  const rows = Array.from(code.querySelectorAll('.fp-line'));
  if (!rows.length) { bar.style.display = 'none'; return; }
  const lineOf = (node) => {
    let n = node;
    while (n && n !== code) {
      if (n.nodeType === 1 && n.classList && n.classList.contains('fp-line')) {
        return Number(n.dataset.ln) || 0;
      }
      n = n.parentNode;
    }
    return 0;
  };
  let start = lineOf(sel.anchorNode);
  let end = lineOf(sel.focusNode);
  if (!start || !end) { bar.style.display = 'none'; return; }
  if (start > end) { const t = start; start = end; end = t; }
  const span = end - start + 1;
  const truncated = span > PREVIEW_SNIPPET_MAX_LINES;
  const snippet = rows
    .filter((r) => { const ln = Number(r.dataset.ln); return ln >= start && ln <= end; })
    .map((r) => { const tx = r.querySelector('.fp-tx'); return tx ? tx.textContent : ''; })
    .slice(0, PREVIEW_SNIPPET_MAX_LINES)
    .join('\n');
  if (!snippet.trim()) { bar.style.display = 'none'; return; }
  currentPreviewSelection = {
    ref: S.currentPreviewRef, start, end,
    snippet: truncated ? `${snippet}\n…（已截断，共 ${span} 行）` : snippet,
  };
  // Position the toolbar just above the selection.
  const range = sel.getRangeAt(0);
  const rect = range.getBoundingClientRect();
  bar.style.display = 'flex';
  const bw = bar.offsetWidth || 120;
  const bh = bar.offsetHeight || 28;
  let left = rect.left + rect.width / 2 - bw / 2;
  let top = rect.top - bh - 6;
  left = Math.max(8, Math.min(left, window.innerWidth - bw - 8));
  if (top < 8) top = rect.bottom + 6;
  bar.style.left = `${Math.round(left)}px`;
  bar.style.top = `${Math.round(top)}px`;
}

/// Build the `@path:start-end` reference + fenced snippet and append it to the
/// prompt textarea (without sending). Paths with spaces get quoted.
function insertPreviewRef(info) {
  const prompt = $('#prompt');
  if (!prompt) return;
  const p = String(info.ref || '').replace(/\\/g, '/');
  const hasSpace = /\s/.test(p);
  const ref = hasSpace ? `@"${p}":${info.start}-${info.end}` : `@${p}:${info.start}-${info.end}`;
  const lang = codeLangForPath(p);
  const fence = '```' + lang;
  const block = `${ref}\n${fence}\n${info.snippet}\n\`\`\``;
  const sep = prompt.value.trim() ? '\n' : '';
  prompt.value = prompt.value + sep + block;
  prompt.focus();
  // Move caret to the end so the user can keep typing the question.
  prompt.setSelectionRange(prompt.value.length, prompt.value.length);
}

/// One-time global wiring: track selection changes and hide the toolbar on
/// scroll / outside clicks. Called from bindUI(); safe to call once.
function bindPreviewSelectionGlobal() {
  if (window.__previewSelBound) return;
  window.__previewSelBound = true;
  document.addEventListener('selectionchange', updatePreviewSelection);
  const pane = $('#pane-files');
  if (pane) pane.addEventListener('scroll', hidePreviewToolbar, { passive: true });
  window.addEventListener('resize', hidePreviewToolbar);
  // Clicking elsewhere in the document (but not the toolbar button) hides it.
  document.addEventListener('mousedown', (e) => {
    const bar = document.getElementById(PREVIEW_TOOLBAR_ID);
    if (bar && !bar.contains(e.target)) {
      // Let the new selection settle first; selectionchange will re-evaluate.
      setTimeout(updatePreviewSelection, 0);
    }
  });
}

// ── file management: download, delete, mkdir, chunked upload ───────────────

/// Trigger a file download. Uses a hidden <a download> click so the browser
/// handles saving without leaving the page.
function downloadFile(path) {
  const a = document.createElement('a');
  a.href = `/api/workspace/download?path=${encodeURIComponent(path)}`;
  a.download = '';
  document.body.appendChild(a);
  a.click();
  a.remove();
}

/// Delete a file or directory after confirmation. Refreshes the tree on success.
async function deletePath(path, isDir) {
  const label = isDir ? '文件夹' : '文件';
  if (!confirm(`确定删除${label}「${path}」？${isDir ? '\n文件夹内的所有内容都会一并删除，此操作不可撤销。' : ''}`)) return;
  try {
    await api('/api/workspace/delete', { method: 'POST', body: JSON.stringify({ path }) });
    appendNote(`已删除${label}：${path}`);
    // If the deleted item was open, close the preview.
    if (S.selectedFile && (S.selectedFile === path || S.selectedFile.startsWith(path + '/'))) {
      S.selectedFile = null;
      const preview = $('#file-preview');
      if (preview) preview.innerHTML = '<div class="fp-path">点击任意文件预览内容</div>';
    }
    await loadTree();
  } catch (err) {
    appendNote(`删除失败：${err.message}`, 'error');
  }
}

/// Prompt for a directory name and create it under the target directory.
async function promptNewDir() {
  const dir = currentUploadDir();
  const name = prompt('输入新文件夹名称：');
  if (!name || !name.trim()) return;
  const clean = name.trim().replace(/[\\/]/g, '');
  if (!clean) { appendNote('文件夹名称不能包含路径分隔符', 'error'); return; }
  const targetPath = dir ? `${dir}/${clean}` : clean;
  try {
    await api('/api/workspace/mkdir', { method: 'POST', body: JSON.stringify({ path: targetPath }) });
    appendNote(`已创建文件夹：${targetPath}`);
    // Ensure the parent chain is expanded before re-render so the new dir shows.
    await loadTree();
    if (dir) {
      S.uploadDir = dir;
      renderUploadTarget();
    }
    S.treeExpanded.add(targetPath);
    toggleTreeDir(targetPath);
  } catch (err) {
    appendNote(`创建文件夹失败：${err.message}`, 'error');
  }
}

// ── chunked upload ─────────────────────────────────────────────────────────
// Mirrors http_file_server_rs: the file is split client-side into 2 MiB chunks,
// each sent as a raw-body POST to /api/workspace/upload/chunk. Chunks are
// written to a single temp file in order, and /complete atomically renames it
// into the workspace. This keeps each request small so a large file never
// blows the server body limit or pins a huge buffer in memory.

const UPLOAD_CHUNK_SIZE = 2 * 1024 * 1024; // must match workspace::UPLOAD_CHUNK_BYTES

/// Upload a single File object via the chunked protocol into `dir`
/// (workspace-relative, '' = root). The server safe_joins `dir/name`, so a
/// nested target still can't escape the workspace.
async function chunkedUpload(file, dir, overwrite = false) {
  const totalChunks = Math.max(1, Math.ceil(file.size / UPLOAD_CHUNK_SIZE));
  const targetPath = dir ? `${dir}/${file.name}` : file.name;
  // 1. init
  const init = await api('/api/workspace/upload/init', {
    method: 'POST',
    body: JSON.stringify({ path: targetPath, total_chunks: totalChunks, overwrite }),
  });
  const uploadId = init.upload_id;
  const progress = $('#upload-progress');
  const showProgress = (pct, label) => {
    if (!progress) return;
    progress.classList.remove('hidden');
    progress.innerHTML = `<div class="up-label">${esc(label)}</div>
      <div class="up-bar"><div class="up-fill" style="width:${pct}%"></div></div>`;
  };
  showProgress(0, `上传中：${targetPath}（0/${totalChunks}）`);
  try {
    // 2. chunks — sequential; the server appends in order to one temp file.
    for (let i = 0; i < totalChunks; i++) {
      const start = i * UPLOAD_CHUNK_SIZE;
      const end = Math.min(start + UPLOAD_CHUNK_SIZE, file.size);
      const blob = file.slice(start, end);
      const params = new URLSearchParams({ upload_id: uploadId, chunk_index: String(i) });
      const res = await fetch(`/api/workspace/upload/chunk?${params}`, {
        method: 'POST',
        headers: { 'content-type': 'application/octet-stream' },
        body: blob,
      });
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        throw new Error(data.error || `HTTP ${res.status}`);
      }
      showProgress(
        Math.round(((i + 1) / totalChunks) * 100),
        `上传中：${targetPath}（${i + 1}/${totalChunks}）`,
      );
    }
    // 3. complete
    const done = await api('/api/workspace/upload/complete', {
      method: 'POST',
      body: JSON.stringify({ upload_id: uploadId }),
    });
    appendNote(`已上传：${done.path}（${done.size} B）`);
    showProgress(100, `上传完成：${targetPath}`);
    setTimeout(() => { if (progress) progress.classList.add('hidden'); }, 2000);
    return done;
  } catch (err) {
    // Clean up the server-side temp file so it doesn't leak.
    try { await api('/api/workspace/upload/abort', { method: 'POST', body: JSON.stringify({ upload_id: uploadId }) }); } catch (_) {}
    if (progress) {
      progress.innerHTML = `<div class="up-label error">上传失败：${esc(err.message)}</div>`;
      setTimeout(() => { if (progress) progress.classList.add('hidden'); }, 4000);
    }
    throw err;
  }
}

/// Recursively read a FileSystemDirectoryEntry into a flat list of {file, rel}
/// objects where `rel` is the path relative to the dropped directory root.
async function readDirectoryEntry(entry, rel = '') {
  const out = [];
  if (entry.isFile) {
    const file = await new Promise((resolve) => entry.file((f) => resolve(f)));
    out.push({ file, rel });
  } else if (entry.isDirectory) {
    const reader = entry.createReader();
    const entries = await new Promise((resolve) => reader.readEntries(resolve));
    for (const child of entries) {
      const childRel = rel ? `${rel}/${child.name}` : child.name;
      out.push(...(await readDirectoryEntry(child, childRel)));
    }
  }
  return out;
}

/// Flatten a DataTransferItemList into a flat list of {file, rel} objects,
/// preserving directory structure via webkitRelativePath or FileSystemEntry API.
async function flattenDroppedItems(items) {
  const out = [];
  for (const item of items) {
    if (item.kind === 'file') {
      const entry = item.webkitGetAsEntry();
      if (entry) {
        out.push(...(await readDirectoryEntry(entry, '')));
      } else {
        const file = item.getAsFile();
        if (file) out.push({ file, rel: file.name });
      }
    }
  }
  return out;
}

/// Handle the file-upload-input change event: upload each selected file into
/// the target directory sequentially, then refresh the tree.
async function handleFileUpload(files) {
  const list = Array.from(files || []).filter((f) => f);
  if (!list.length) return;
  const dir = currentUploadDir();
  for (const file of list) {
    // Check for an existing file in the target dir — offer overwrite or skip.
    const targetPath = dir ? `${dir}/${file.name}` : file.name;
    const exists = await fileExists(targetPath);
    let overwrite = false;
    if (exists) {
      const choice = confirm(`目标目录已存在文件「${targetPath}」，是否覆盖？\n点击取消则跳过此文件。`);
      if (!choice) { appendNote(`已跳过：${file.name}`); continue; }
      overwrite = true;
    }
    try {
      await chunkedUpload(file, dir, overwrite);
    } catch (_) { /* error already shown by chunkedUpload */ }
  }
  await loadTree();
  // Re-select the upload target dir after refresh so it stays where the user aimed.
  if (dir) {
    S.uploadDir = dir;
    renderUploadTarget();
  }
}

/// Handle a drag-and-drop upload: each dropped file lands at
/// `dir/rel` where `rel` preserves the directory structure from the drop.
/// If nothing is selected on the files pane, the drop goes to the workspace root.
async function handleDropUpload(items) {
  const list = Array.from(items || []).filter((i) => i);
  if (!list.length) return;
  const dir = currentUploadDir();
  let uploaded = 0;
  let skipped = 0;
  for (const { file, rel } of list) {
    const targetPath = dir ? `${dir}/${rel}` : rel;
    const exists = await fileExists(targetPath);
    let overwrite = false;
    if (exists) {
      const choice = confirm(`目标已存在「${targetPath}」，是否覆盖？\n点击取消则跳过此文件。`);
      if (!choice) { skipped++; continue; }
      overwrite = true;
    }
    try {
      await chunkedUpload(file, dir, overwrite);
      uploaded++;
    } catch (_) { /* error already shown by chunkedUpload */ }
  }
  if (uploaded || skipped) {
    appendNote(`已上传 ${uploaded} 个文件${skipped ? `，跳过 ${skipped} 个` : ''}`);
  }
  await loadTree();
  if (dir) {
    S.uploadDir = dir;
    renderUploadTarget();
  }
}

/// Lightweight existence check for a workspace-relative file path.
async function fileExists(path) {
  try {
    const data = await api(`/api/workspace/file?path=${encodeURIComponent(path)}`);
    return !!data.path;
  } catch (_) { return false; }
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

/// Status line for an MCP card. Two independent facts are deliberately kept
/// apart: what the current session's cached Agent connected at build time
/// (authoritative for tool calls) and what an on-demand probe found when the
/// card was expanded. Before either exists, say so instead of guessing —
/// the static report has no connection state of its own.
function mcpStatusLine(s) {
  if (s.disabled) return { text: '已禁用，不参与构建', err: false };
  const build = S.buildServers.get(s.name);
  let main = '尚未连接（展开会现场连一次）';
  let err = false;
  if (build) {
    if (build.status === 'ok') {
      main = `构建时联通 · ${build.tools || 0} 个工具`;
    } else if (build.status === 'error') {
      main = `构建时连接失败${build.error ? `：${build.error}` : ''}`;
      err = true;
    } else {
      main = `构建状态：${build.status || '未知'}`;
    }
  }
  const probe = S.mcpTools.get(s.name);
  let note = '';
  // Show when the probe ran: the result is cached in the browser, so a stale
  // failure (server was down at that moment) must not look like a live one.
  const at = probe && probe.at ? ` · ${fmtTime(probe.at)}` : '';
  if (probe && probe.state === 'ok') note = `现场探测 · ${probe.tools.length} 个工具${at}`;
  if (probe && probe.state === 'error') { note = `现场探测 · 连接失败${at}`; err = true; }
  return { text: note ? `${main} · ${note}` : main, err };
}

/// Where this MCP definition actually came from. Skills render their SKILL.md
/// path; MCP cards must do the same, otherwise `USER` / `workspace` tags alone
/// don't tell an admin which mcp.json (or which DB) to edit.
function mcpSourcePath(s, roots) {
  const source = s.source || '';
  if (source === 'ws-db') return '<工作区>/.rcode/workspace.sqlite · mcp 表';
  if (source === 'managed') return '<用户目录>/.rcode/config.sqlite · mcp 表';
  const root = (roots || []).find((r) => r.kind === source);
  if (!root) return '';
  return `${String(root.path).replace(/[\\/]+$/, '')}/.agents/mcp.json`;
}

function mcpServerCard(s, roots) {
  const open = S.mcpExpanded.has(s.name);
  const cache = S.mcpTools.get(s.name);
  const status = mcpStatusLine(s);
  const sourcePath = mcpSourcePath(s, roots);
  const cap = managedCap('mcp', s.name);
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
        <span class="cap-tag">${esc(s.transport)} · ${esc(sourceLabel(s.source))}</span>
        ${s.disabled ? '<span class="cap-off">已禁用</span>' : ''}
      </div>
      <div class="cap-desc${status.err ? ' err' : ''}">${esc(status.text)}</div>
      ${sourcePath ? `<code class="cap-src">${esc(sourcePath)}</code>` : ''}
      ${capVersionActions('mcp', cap, s.name)}
      ${open ? `<div class="mcp-tools">${body}</div>` : ''}
    </div>`;
}

// ── workspace-scoped capabilities (admin only) ────────────────────────────
// No separate narrow list: each skill / MCP card carries its own
// "转入版本管理" action. Clicking it copies that single item into
// <workspace>/.rcode/workspace.sqlite with a v1 snapshot; the card then shows
// 工作区数据库 + version and offers 版本 / 禁用 actions.
function isWsAdmin() { return typeof isAdmin === 'function' && isAdmin(); }

function managedCap(kind, name) {
  if (!isWsAdmin()) return null;
  return (((S.workspaceCaps || {})[kind]) || []).find((x) => x.name === name) || null;
}

function sourceLabel(source) {
  if (source === 'ws-db') return '工作区数据库';
  if (source === 'managed') return '全局托管库';
  if (source === 'user') return '用户目录';
  if (source === 'workspace') return '工作区';
  return source || '';
}

function capVersionActions(kind, cap, name, path) {
  if (!isWsAdmin()) return '';
  if (cap) {
    return `
      <div class="cap-actions">
        <span class="cap-managed">工作区数据库 · v${cap.active_version || 1}</span>
        <button class="btn ghost small" data-ws-version-id="${kind}" data-id="${esc(cap.id)}">版本</button>
        <button class="btn ghost small" data-ws-toggle="${kind}" data-id="${esc(cap.id)}">${cap.enabled ? '禁用' : '启用'}</button>
      </div>`;
  }
  return `
    <div class="cap-actions">
      <button class="btn ghost small" data-ws-add="${kind}" data-name="${esc(name)}"${path ? ` data-path="${esc(path)}"` : ''}>转入版本管理</button>
    </div>`;
}

function workspaceCapBar() {
  if (!isWsAdmin()) return '';
  const caps = S.workspaceCaps || { mcp: [], skills: [] };
  return `
    <div class="cap-ws-bar">
      <span>工作区版本管理 · 已纳管 ${caps.mcp.length + caps.skills.length} 项（点卡片上的「转入版本管理」逐项纳入）</span>
      <button class="btn ghost small" id="ws-import-mcp">导入全部 mcp.json</button>
      <button class="btn ghost small" id="ws-import-skills">导入全部 skills</button>
    </div>`;
}

async function importOneWorkspaceCap(kind, name, path) {
  try {
    const data = await api('/api/capabilities/workspace/import-one', {
      method: 'POST',
      body: JSON.stringify({ kind, name, path: path || null }),
    });
    appendNote(data.already_managed
      ? `「${name}」已在版本管理中`
      : `「${name}」已转入工作区数据库版本管理`);
    // The previous Agent build's connection state no longer applies to the
    // DB-backed definition; don't show a stale "disabled" line.
    S.buildServers.delete(name);
    await loadCapabilities();
  } catch (err) {
    appendNote(`转入版本管理失败：${err.message}`, 'error');
  }
}

function openWorkspaceVersion(kind, id) {
  const idx = (((S.workspaceCaps || {})[kind]) || []).findIndex((x) => x.id === id);
  if (idx >= 0) openVersionPanel(kind, idx, 'workspace');
}

async function loadWorkspaceCapabilities() {
  if (typeof isAdmin !== 'function' || !isAdmin()) {
    S.workspaceCaps = { mcp: [], skills: [] };
    return;
  }
  try {
    const [mcp, skills] = await Promise.all([
      api('/api/capabilities/workspace/mcp'),
      api('/api/capabilities/workspace/skills'),
    ]);
    S.workspaceCaps = { mcp: mcp.items || [], skills: skills.items || [] };
  } catch (err) {
    S.workspaceCaps = { mcp: [], skills: [] };
  }
}

async function importWorkspaceCaps(kind) {
  try {
    const data = await api('/api/capabilities/workspace/import', {
      method: 'POST',
      body: JSON.stringify({ kind }),
    });
    const label = kind === 'mcp' ? 'MCP' : '技能';
    appendNote(`工作区${label}导入完成：新增 ${data.added || 0}，跳过 ${data.skipped || 0}`);
    if (data.errors && data.errors.length) console.warn('[workspace capability import]', data.errors);
    await loadCapabilities();
  } catch (err) {
    appendNote(`导入工作区能力失败：${err.message}`, 'error');
  }
}

async function toggleWorkspaceCap(kind, id) {
  const item = ((S.workspaceCaps || {})[kind] || []).find((x) => x.id === id);
  if (!item) return;
  try {
    await api('/api/capabilities/workspace/toggle', {
      method: 'POST',
      body: JSON.stringify({ kind, id, enabled: !item.enabled }),
    });
    S.buildServers.delete(item.name);
    await loadCapabilities();
  } catch (err) {
    appendNote(`切换工作区能力失败：${err.message}`, 'error');
  }
}

async function deleteWorkspaceCap(kind, id) {
  const item = ((S.workspaceCaps || {})[kind] || []).find((x) => x.id === id);
  if (!item) return;
  if (!confirm(`确定删除工作区${kind === 'mcp' ? ' MCP ' : '技能'}「${item.name}」？`)) return;
  try {
    await api(`/api/capabilities/workspace/${kind}/${encodeURIComponent(id)}`, { method: 'DELETE' });
    await loadCapabilities();
  } catch (err) {
    appendNote(`删除工作区能力失败：${err.message}`, 'error');
  }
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
  if (badge) badge.textContent = skills.filter((s) => !s.disabled).length + servers.filter((s) => !s.disabled).length;

  const roots = (d.roots || []).map((r) => `
    <div class="cap-root">
      <span class="cap-tag">${esc(r.kind)}</span>
      <code>${esc(r.path)}</code>
      <span class="cap-flags">skills ${r.skills ? '✓' : '—'} · mcp.json ${r.mcp ? '✓' : '—'}</span>
    </div>`).join('');
  const skillCards = skills.length ? skills.map((s) => `
    <div class="cap-card">
      <div class="cap-head"><strong>${esc(s.name)}</strong><span class="cap-tag">${esc(sourceLabel(s.source))}</span>${s.disabled ? '<span class="cap-off">已禁用</span>' : ''}</div>
      <div class="cap-desc${s.disabled ? ' disabled-text' : ''}">${esc(s.description || '')}</div>
      <code>${esc(s.path)}</code>
      ${capVersionActions('skills', managedCap('skills', s.name), s.name, s.path)}
    </div>`).join('') : '<div class="pane-empty">未发现技能（skills/&lt;name&gt;/SKILL.md）</div>';
  const serverCards = servers.length ? servers.map((s) => mcpServerCard(s, d.roots)).join('')
    : '<div class="pane-empty">未配置 MCP server</div>';
  const errorBlock = errors.length
    ? `<div class="cap-errors">${errors.map((e) => `<div>· ${esc(e)}</div>`).join('')}</div>` : '';
  // Connection problems from this session's last Agent build. The transcript
  // note points here, so they must actually be listed; a stale report (from
  // before an mcp.json edit) is fine as long as it is labelled as such.
  const buildBlock = (S.buildErrors || []).length
    ? `<div class="cap-errors"><div>本会话上次构建${S.buildAt ? `（${esc(fmtTime(S.buildAt))}）` : ''}的连接提示：</div>${S.buildErrors.map((e) => `<div>· ${esc(e)}</div>`).join('')}</div>`
    : '';

  const agentsMdLine = d.agents_md_bytes > 0
    ? `<div class="cap-root"><span class="cap-tag">project</span><code>AGENTS.md</code><span class="cap-flags">已注入系统提示词 · ${(d.agents_md_bytes / 1024).toFixed(1)} KiB</span></div>`
    : `<div class="cap-root"><span class="cap-tag">project</span><code>AGENTS.md</code><span class="cap-flags">未找到（工作区根目录无此文件）</span></div>`;

  pane.innerHTML = `
    <div class="cap-bar">
      <div class="pane-title">能力来源 · ${esc(d.workspace || '')}</div>
      <button id="btn-reload-agents" class="btn ghost small">⟳ 重新加载</button>
    </div>
    ${workspaceCapBar()}
    <div class="cap-roots">${roots}</div>
    ${agentsMdLine}
    ${errorBlock}
    ${buildBlock}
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
  const impMcp = $('#ws-import-mcp');
  if (impMcp) impMcp.onclick = () => importWorkspaceCaps('mcp');
  const impSkills = $('#ws-import-skills');
  if (impSkills) impSkills.onclick = () => importWorkspaceCaps('skills');
  pane.querySelectorAll('[data-ws-toggle]').forEach((el) => {
    el.onclick = (e) => { e.stopPropagation(); toggleWorkspaceCap(el.dataset.wsToggle, el.dataset.id); };
  });
  pane.querySelectorAll('[data-ws-add]').forEach((el) => {
    el.onclick = (e) => {
      e.stopPropagation();
      importOneWorkspaceCap(el.dataset.wsAdd, el.dataset.name, el.dataset.path);
    };
  });
  pane.querySelectorAll('[data-ws-version-id]').forEach((el) => {
    el.onclick = (e) => { e.stopPropagation(); openWorkspaceVersion(el.dataset.wsVersionId, el.dataset.id); };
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
    S.mcpTools.set(name, { state: 'ok', tools: data.tools || [], at: Date.now() });
  } catch (err) {
    S.mcpTools.set(name, { state: 'error', error: err.message, at: Date.now() });
  }
  renderCapabilities();
}

async function loadCapabilities() {
  try {
    const [data] = await Promise.all([api('/api/agents'), loadWorkspaceCapabilities()]);
    S.capabilities = data;
    renderCapabilities();
    // 方案 B：打开面板时自动对每个已启用的 MCP 服务做一次现场探测，
    // 没连上的服务直接以红色错误显示在卡片状态行（复用 mcpStatusLine 已有的 error 渲染）。
    // 探测结果缓存进 S.mcpTools，不会重复发请求。
    const servers = (data.mcp_servers || []).filter((s) => !s.disabled);
    await Promise.all(servers.map(async (s) => {
      try {
        const probe = await api('/api/agents/mcp-tools', {
          method: 'POST',
          body: JSON.stringify({ name: s.name }),
        });
        S.mcpTools.set(s.name, { state: 'ok', tools: probe.tools || [], at: Date.now() });
      } catch (err) {
        S.mcpTools.set(s.name, { state: 'error', error: err.message, at: Date.now() });
      }
    }));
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

// ── context statistics (dsh-context port) ────────────────────────────────────
// The server computes real provider-reported token usage plus an estimated
// remainder for messages that carry no usage, then returns the current window
// pressure and compaction history. We cache the last payload so switching back
// to the tab is instant.

// Selected mode of the per-request trend chart. Module-level so a mode click
// re-renders the card without refetching; a fresh payload keeps the choice.
let ctxTrendMode = 'total';

function fmtDur(ms) {
  const v = ms || 0;
  if (v >= 60000) return (v / 60000).toFixed(1) + 'm';
  if (v >= 1000) return (v / 1000).toFixed(1) + 's';
  return v + 'ms';
}

// Build the drill-down categories shown by the context browser. Every number
// comes straight from the stats payload: the two fixed slices from the
// `context_fixed` snapshot, tool-result tokens from the per-tool ranking, and
// the message-kind totals from the transcript estimates. Returns [] when the
// session has nothing measurable yet.
function contextBrowserData(stats) {
  const comp = stats.composition || {};
  const toolDefCount = comp.tool_def_count ?? 0;
  const cats = [
    {
      name: '系统提示词', color: CTX_PALETTE[0], tok: comp.fixed_system_prompt || 0,
      items: [{ lab: '组合后的角色提示词 + 基线 + shell 提示 + 技能/AGENTS.md', tok: comp.fixed_system_prompt || 0 }],
    },
    {
      name: '工具定义', color: CTX_PALETTE[1], tok: comp.fixed_tool_defs || 0,
      items: [{ lab: `${toolDefCount} 个工具的 JSON schema 定义`, tok: comp.fixed_tool_defs || 0 }],
    },
    {
      name: '用户消息', color: CTX_PALETTE[2], tok: comp.user || 0,
      items: [{ lab: `${stats.message_breakdown?.user ?? 0} 条用户消息（估算）`, tok: comp.user || 0 }],
    },
    {
      name: '助手回答', color: CTX_PALETTE[3], tok: comp.assistant || 0,
      items: [{ lab: `${stats.message_breakdown?.assistant ?? 0} 条助手回复正文（估算）`, tok: comp.assistant || 0 }],
    },
    {
      name: '推理思考', color: CTX_PALETTE[4], tok: comp.reasoning || 0,
      items: [{ lab: `${stats.message_breakdown?.assistant ?? 0} 轮的 thinking 块（估算）`, tok: comp.reasoning || 0 }],
    },
  ];
  const toolItems = (stats.tool_rank || []).map((r) => ({
    lab: `${r.name} · ${fmtNum(r.tokens)} tokens`,
    tok: r.tokens || 0,
  }));
  cats.push({ name: '工具结果', color: CTX_PALETTE[5], tok: comp.tool_results || 0, items: toolItems });
  return cats.filter((c) => c.tok > 0 || c.items.some((i) => i.tok > 0));
}

/// Collapsible drill-down tree. One row per category; expanding lists the
/// items that make it up. No content text is shown — the transcript text is
/// not part of the stats payload, so each item carries its name and tokens.
function contextBrowserHtml(cats) {
  if (!cats.length) return '<div class="ctx-foot">暂无可浏览的上下文构成。</div>';
  const total = cats.reduce((a, c) => a + c.tok, 0);
  return cats.map((c, ci) => {
    const pctv = total > 0 ? ((c.tok / total) * 100).toFixed(1) : '0.0';
    const items = c.items.map((it) => `
        <div class="ctx-br-item">
          <span class="ctx-br-lab">${esc(it.lab)}</span>
          <span class="ctx-br-tok">≈${compactNum(it.tok)}</span>
        </div>`).join('');
    return `
      <div class="ctx-br-cat">
        <div class="ctx-br-head" data-cat="${ci}">
          <span class="ctx-br-caret">▶</span>
          <span class="ctx-br-dot" style="background:${c.color}"></span>
          <span class="ctx-br-name">${esc(c.name)}</span>
          <span class="ctx-br-meta">≈${compactNum(c.tok)} · ${pctv}%</span>
        </div>
        <div class="ctx-br-items">${items}</div>
      </div>`;
  }).join('');
}

async function loadContextStats() {
  const pane = $('#pane-context');
  if (!pane || !S.currentId) return;
  try {
    const stats = await api(`/api/sessions/${encodeURIComponent(S.currentId)}/context-stats`);
    S.contextStats = stats;
    renderContext(stats);
  } catch (err) {
    pane.innerHTML = `<div class="pane-empty">统计加载失败：${esc(err.message)}</div>`;
  }
}

// ── memory pane: list stored memories (workspace + global scopes) ──────────
async function loadMemory() {
  const pane = $('#pane-memory');
  if (!pane) return;
  try {
    const data = await api(`/api/memory?session=${encodeURIComponent(S.currentId || '')}`);
    S.memories = data;
    renderMemory(data);
  } catch (err) {
    pane.innerHTML = `<div class="pane-empty">记忆加载失败：${esc(err.message)}</div>`;
  }
}

function memoryBadge(kind) {
  return kind === 'experience'
    ? '<span class="mem-badge exp">经验</span>'
    : '<span class="mem-badge pit">坑</span>';
}

function memoryCard(m, scope) {
  const exp = m.expires_at ? ` · 过期 ${new Date(m.expires_at).toLocaleDateString('zh-CN')}` : '';
  const kw = (m.keywords || '').split(',').map((k) => k.trim()).filter(Boolean)
    .map((k) => `<span class="mem-kw">${esc(k)}</span>`).join('');
  return `
    <div class="mem-card" data-id="${esc(m.id)}" data-scope="${scope}">
      <div class="mem-head">
        ${memoryBadge(m.kind)}
        <span class="mem-title">${esc(m.title || '')}</span>
        <button class="mem-del" title="删除这条记忆" data-id="${esc(m.id)}" data-scope="${scope}">✕</button>
      </div>
      <div class="mem-content">${esc(m.content || '')}</div>
      <div class="mem-meta">${kw}${exp}</div>
    </div>`;
}

function renderMemory(data) {
  const pane = $('#pane-memory');
  if (!pane) return;
  const ws = data.workspace || [];
  const gl = data.global || [];
  const total = ws.length + gl.length;
  const badge = $('#badge-memory');
  if (badge) badge.textContent = total;
  if (!total) {
    pane.innerHTML = '<div class="pane-empty">还没有记忆<br>任务完成后 agent 会把可复用的经验/坑存到这里；过期的不会显示</div>';
    return;
  }
  const section = (title, list, scope) => `
    <div class="pane-title">${title} · ${list.length}</div>
    ${list.length ? list.map((m) => memoryCard(m, scope)).join('') : '<div class="pane-empty small">（空）</div>'}`;
  pane.innerHTML =
    section('本工作区记忆', ws, 'workspace') +
    section('全局记忆', gl, 'global');
  // Delete binding (delegated).
  pane.querySelectorAll('.mem-del').forEach((btn) => {
    btn.onclick = async () => {
      if (!confirm('删除这条记忆？')) return;
      try {
        await api(`/api/memory/${encodeURIComponent(btn.dataset.id)}?scope=${btn.dataset.scope}&session=${encodeURIComponent(S.currentId || '')}`, { method: 'DELETE' });
        await loadMemory();
      } catch (err) {
        alert(`删除失败：${err.message}`);
      }
    };
  });
}

function fmtNum(n) {
  return (n ?? 0).toLocaleString('en-US');
}

function contextBar(pct, threshold, window) {
  const safe = Math.max(0, Math.min(100, pct));
  const thrPct = window > 0 ? Math.min(100, (threshold / window) * 100) : 80;
  const cls = safe >= 90 ? 'crit' : safe >= 70 ? 'warn' : '';
  return `<div class="ctx-bar ${cls}" title="${safe.toFixed(1)}% 已占用">`
    + `<div class="ctx-bar-fill" style="width:${safe}%;"></div>`
    + `<div class="ctx-bar-threshold" style="left:${thrPct}%;"></div>`
    + `</div>`;
}

// ── inline-SVG charts (zero dependencies, matches the project's no-build rule)
const CTX_PALETTE = ['#8b83f5', '#4d8fe0', '#48d597', '#e3b341', '#ff6b6b', '#5fd4e8', '#f28fb2', '#a39bf7'];

/// Donut chart. `slices` = [{ label, value, color }]. Returns '' when empty.
function contextDonut(slices) {
  const data = slices.filter((s) => (s.value || 0) > 0);
  const total = data.reduce((acc, s) => acc + s.value, 0);
  if (!total) return '';
  const size = 132, r = 52, cx = size / 2, cy = size / 2;
  const circ = 2 * Math.PI * r;
  let offset = 0;
  const segs = data.map((s, i) => {
    const frac = s.value / total;
    const len = frac * circ;
    const seg = `<circle class="ctx-donut-seg" cx="${cx}" cy="${cy}" r="${r}" fill="none"`
      + ` stroke="${s.color || CTX_PALETTE[i % CTX_PALETTE.length]}" stroke-width="20"`
      + ` stroke-dasharray="${len.toFixed(2)} ${(circ - len).toFixed(2)}"`
      + ` stroke-dashoffset="${(-offset).toFixed(2)}"><title>${esc(s.label)}: ${fmtNum(s.value)}</title></circle>`;
    offset += len;
    return seg;
  }).join('');
  const legend = data.map((s, i) => `
    <div class="ctx-legend-item">
      <i style="background:${s.color || CTX_PALETTE[i % CTX_PALETTE.length]}"></i>
      <span class="ctx-legend-label">${esc(s.label)}</span>
      <span class="ctx-legend-val">${fmtNum(s.value)}</span>
      <span class="ctx-legend-pct">${((s.value / total) * 100).toFixed(0)}%</span>
    </div>`).join('');
  return `
    <div class="ctx-donut-wrap">
      <svg class="ctx-donut" viewBox="0 0 ${size} ${size}" width="${size}" height="${size}">
        <circle cx="${cx}" cy="${cy}" r="${r}" fill="none" stroke="var(--panel-3)" stroke-width="20"/>
        ${segs}
        <text x="${cx}" y="${cy - 4}" class="ctx-donut-total">${compactNum(total)}</text>
        <text x="${cx}" y="${cy + 12}" class="ctx-donut-cap">tokens</text>
      </svg>
      <div class="ctx-legend">${legend}</div>
    </div>`;
}

function compactNum(n) {
  const v = Number(n) || 0;
  if (v >= 1e6) return (v / 1e6).toFixed(1) + 'M';
  if (v >= 1e3) return (v / 1e3).toFixed(1) + 'k';
  return String(v);
}

/// Multi-mode vertical bar chart of the per-request usage series. `points` =
/// [{ total, input, output, cache_read, cache_write, reasoning }]. Modes are
/// token-only because per-request *timing* is not in the series (the event log
/// yields cumulative timing only); timing is shown as an aggregate card.
function contextTrendChart(points, mode) {
  if (!points.length) return '<div class="ctx-foot">还没有逐请求用量数据。</div>';
  const W = 520, H = 130, padL = 6, padB = 16, padT = 6;
  const innerH = H - padB - padT;
  const n = points.length;
  const gap = n > 40 ? 1 : 2;
  const bw = Math.max(2, (W - padL * 2 - gap * (n - 1)) / n);
  const val = (p) => {
    if (mode === 'cache') return p.cache_read || 0;
    if (mode === 'input') return p.input || 0;
    if (mode === 'output') return p.output || 0;
    return p.total || 0;
  };
  const max = Math.max(...points.map(val), 1);
  const bars = points.map((p, i) => {
    const v = val(p);
    const h = Math.max(1, (v / max) * innerH);
    const x = padL + i * (bw + gap);
    const y = padT + innerH - h;
    let body = '';
    if (mode === 'total') {
      // Stacked composition: cached portion (green) under the non-cached rest.
      const cacheH = Math.max(0, Math.min(h, ((p.cache_read || 0) / max) * innerH));
      const cacheSeg = cacheH > 0
        ? `<rect x="${x.toFixed(1)}" y="${(y + h - cacheH).toFixed(1)}" width="${bw.toFixed(1)}" height="${cacheH.toFixed(1)}" fill="var(--green)" opacity="0.6"/>`
        : '';
      body = `<rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${bw.toFixed(1)}" height="${h.toFixed(1)}" fill="var(--accent)" opacity="0.9"/>${cacheSeg}`;
    } else {
      const fill = mode === 'cache' ? 'var(--green)' : mode === 'input' ? 'var(--accent-2)' : 'var(--amber)';
      body = `<rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${bw.toFixed(1)}" height="${h.toFixed(1)}" fill="${fill}" opacity="0.9"/>`;
    }
    return body + `<rect x="${x.toFixed(1)}" y="${padT}" width="${Math.max(bw, 4).toFixed(1)}" height="${innerH}" fill="transparent"><title>#${i + 1} · 总 ${fmtNum(p.total)} · 入 ${fmtNum(p.input)} · 出 ${fmtNum(p.output)} · 缓存读 ${fmtNum(p.cache_read)}</title></rect>`;
  }).join('');
  const labels = {
    total: '峰值 ' + compactNum(max) + ' · 绿=缓存命中部分',
    cache: '缓存读峰值 ' + compactNum(max),
    input: '输入峰值 ' + compactNum(max),
    output: '输出峰值 ' + compactNum(max),
  };
  return `
    <div class="ctx-trend">
      <svg viewBox="0 0 ${W} ${H}" width="100%" height="${H}" preserveAspectRatio="none">
        <line x1="0" y1="${padT + innerH}" x2="${W}" y2="${padT + innerH}" stroke="var(--border)"/>
        ${bars}
      </svg>
      <div class="ctx-trend-axis">
        <span>${labels[mode] || labels.total}</span>
        <span>${n} 轮请求 · 每柱为一次模型响应</span>
      </div>
    </div>`;
}

/// Mode switch for the trend chart. Renders the buttons; `renderContext` wires
/// the click handlers so a mode change re-renders only this card.
function contextTrendModes(current) {
  const modes = [
    ['total', '总量'],
    ['cache', '缓存读'],
    ['input', '输入'],
    ['output', '输出'],
  ];
  return `<div class="ctx-trend-modes">${modes.map(([id, label]) =>
    `<button class="ctx-trend-mode${id === current ? ' on' : ''}" data-mode="${id}">${label}</button>`
  ).join('')}</div>`;
}

/// Horizontal bar list: [{ name, tokens }] ranked by tokens desc.
function contextToolBars(rows) {
  if (!rows.length) return '<div class="ctx-foot">还没有工具结果可统计。</div>';
  const max = Math.max(...rows.map((r) => r.tokens || 0), 1);
  return rows.map((r, i) => {
    const pctv = (r.tokens / max) * 100;
    return `
      <div class="ctx-tool-row">
        <span class="ctx-tool-name">${esc(r.name || '(unknown)')}</span>
        <span class="ctx-tool-track"><i style="width:${pctv.toFixed(1)}%;background:${CTX_PALETTE[i % CTX_PALETTE.length]}"></i></span>
        <span class="ctx-tool-val">${compactNum(r.tokens)}</span>
      </div>`;
  }).join('');
}

function renderContext(stats) {
  const pane = $('#pane-context');
  if (!pane) return;

  const usage = stats.provider_tokens || {};
  const msg = stats.message_breakdown || {};
  const compactions = stats.compactions || [];
  const trend = stats.trend || [];
  const toolRank = (stats.tool_rank || []).slice(0, 8);

  // ── 1. window pressure card ────────────────────────────────────────────
  const pct = stats.usage_pct ?? 0;
  const estTokens = stats.window_tokens ?? stats.estimated_context_tokens ?? 0;
  const window = stats.window ?? 0;
  const threshold = stats.threshold_tokens ?? 0;
  const remain = Math.max(0, window - estTokens);
  const compactOn = !!stats.compaction_enabled;
  const cacheHit = stats.cache_hit_pct ?? 0;

  const pressureHtml = `
    <div class="ctx-card">
      <div class="ctx-card-head">
        <strong>上下文窗口占用（当前）</strong>
        <span class="ctx-badge ${compactOn ? 'ok' : 'off'}">${compactOn ? '自动压缩开启' : '自动压缩关闭'}</span>
      </div>
      <div class="ctx-big">
        <span class="ctx-num">${fmtNum(estTokens)}</span>
        <span class="ctx-den">/ ${fmtNum(window)} tokens</span>
        <span class="ctx-pct ${pct >= 80 ? 'warn' : ''}">${pct.toFixed(1)}%</span>
      </div>
      ${contextBar(pct, threshold, window)}
      <div class="ctx-row"><span>触发压缩阈值</span><code>${fmtNum(threshold)} tokens (${Math.round((stats.threshold_tokens / window) * 100)}%)</code></div>
      <div class="ctx-row"><span>剩余可用</span><code>${fmtNum(remain)} tokens</code></div>
      <div class="ctx-row"><span>缓存命中率</span><code style="color:var(--green)">${cacheHit.toFixed(1)}%</code></div>
      <div class="ctx-foot">含<strong>系统提示词 + 工具定义</strong>的固定开销和压缩后<strong>实际发送给模型</strong>的会话内容。黄线为压缩阈值；下方「累计消耗」是历史累计，只增不减。</div>
    </div>`;

  // ── 2. token composition donut (now includes fixed overhead) ───────────
  const comp = stats.composition || {};
  const donutSlices = [
    { label: '系统提示词', value: comp.fixed_system_prompt || 0, color: CTX_PALETTE[0] },
    { label: '工具定义', value: comp.fixed_tool_defs || 0, color: CTX_PALETTE[1] },
    { label: '用户消息', value: comp.user || 0, color: CTX_PALETTE[2] },
    { label: '助手回答', value: comp.assistant || 0, color: CTX_PALETTE[3] },
    { label: '推理思考', value: comp.reasoning || 0, color: CTX_PALETTE[4] },
    { label: '工具结果', value: comp.tool_results || 0, color: CTX_PALETTE[5] },
  ];
  const toolDefCount = comp.tool_def_count ?? 0;
  const compHtml = `
    <div class="ctx-card">
      <div class="ctx-card-head"><strong>Token 组成（按来源）</strong><span class="ctx-badge dim">${toolDefCount} 个工具 · 点图例聚焦</span></div>
      ${contextDonut(donutSlices) || '<div class="ctx-foot">暂无可统计内容。</div>'}
    </div>`;

  // ── 3. real provider usage (cumulative) ───────────────────────────────
  const reports = stats.usage_reports ?? 0;
  const usageHtml = `
    <div class="ctx-card">
      <div class="ctx-card-head"><strong>累计消耗（真实用量）</strong><span class="ctx-badge dim">${reports} 轮报告</span></div>
      ${reports > 0 ? `
        <div class="ctx-row"><span>Input</span><code>${fmtNum(usage.input)}</code></div>
        <div class="ctx-row"><span>Output</span><code>${fmtNum(usage.output)}</code></div>
        <div class="ctx-row"><span>Cache Read</span><code>${fmtNum(usage.cache_read)}</code></div>
        <div class="ctx-row"><span>Cache Write</span><code>${fmtNum(usage.cache_write)}</code></div>
        <div class="ctx-row"><span>Reasoning</span><code>${fmtNum(usage.reasoning)}</code></div>
        <div class="ctx-row"><span><strong>累计 Total</strong></span><code><strong>${fmtNum(usage.total)}</strong></code></div>
      ` : '<div class="ctx-foot">当前会话还没有模型 usage 报告（尚未对话，或模型未回传 usage）。</div>'}
    </div>`;

  // ── 4. per-request trend chart ────────────────────────────────────────
  const trendHtml = `
    <div class="ctx-card">
      <div class="ctx-card-head"><strong>逐请求上下文趋势</strong></div>
      ${contextTrendModes(ctxTrendMode)}
      ${contextTrendChart(trend, ctxTrendMode)}
    </div>`;

  // ── 4b. timing & throughput (aggregate, from the persisted event log) ──
  const tm = stats.timing || {};
  const hasTiming = (tm.total_ms ?? 0) > 0 || (tm.tool_exec_count ?? 0) > 0;
  const modelMs = tm.model_ms || 0;
  const toolMs = tm.tool_exec_ms || 0;
  const totalMs = tm.total_ms || 0;
  const toolShare = totalMs > 0 ? (toolMs / totalMs) * 100 : 0;
  const waitShare = totalMs > 0 ? ((tm.model_wait_ms || 0) / totalMs) * 100 : 0;
  const thinkShare = totalMs > 0 ? ((tm.model_think_ms || 0) / totalMs) * 100 : 0;
  const timingHtml = `
    <div class="ctx-card">
      <div class="ctx-card-head"><strong>耗时与吞吐</strong><span class="ctx-badge dim">${tm.tool_exec_count ?? 0} 次工具调用</span></div>
      ${hasTiming ? `
        <div class="ctx-grid ctx-grid-3">
          <div class="ctx-metric"><div class="ctx-metric-val">${fmtDur(tm.model_wait_ms || 0)}</div><div class="ctx-metric-lab">模型等待</div></div>
          <div class="ctx-metric"><div class="ctx-metric-val">${fmtDur(tm.model_think_ms || 0)}</div><div class="ctx-metric-lab">模型思考</div></div>
          <div class="ctx-metric"><div class="ctx-metric-val" style="color:var(--green)">${fmtDur(toolMs)}</div><div class="ctx-metric-lab">工具执行</div></div>
        </div>
        <div class="ctx-timebar">
          <i style="flex:${waitShare};background:var(--accent)" title="模型等待 ${fmtDur(tm.model_wait_ms || 0)}"></i>
          <i style="flex:${thinkShare};background:var(--accent-2)" title="模型思考 ${fmtDur(tm.model_think_ms || 0)}"></i>
          <i style="flex:${toolShare};background:var(--green)" title="工具执行 ${fmtDur(toolMs)}"></i>
        </div>
        <div class="ctx-row"><span>总耗时</span><code>${fmtDur(totalMs)}</code></div>
        <div class="ctx-row"><span>输出吞吐</span><code>${(stats.throughput_tok_per_s ?? 0).toFixed(1)} tok/s</code></div>
      ` : '<div class="ctx-foot">本会话还没有可统计的耗时（尚未对话）。</div>'}
    </div>`;

  // ── 4c. context browser (drill-down by source) ────────────────────────
  const browserCats = contextBrowserData(stats);
  const browserHtml = `
    <div class="ctx-card">
      <div class="ctx-card-head"><strong>上下文浏览器</strong><span class="ctx-badge dim">点分类展开</span></div>
      ${contextBrowserHtml(browserCats)}
    </div>`;

  // ── 5. per-tool token ranking ─────────────────────────────────────────
  const toolHtml = `
    <div class="ctx-card">
      <div class="ctx-card-head"><strong>工具消耗排行</strong><span class="ctx-badge dim">Top ${toolRank.length}</span></div>
      ${contextToolBars(toolRank)}
    </div>`;

  // ── 6. message breakdown ──────────────────────────────────────────────
  const msgHtml = `
    <div class="ctx-card">
      <div class="ctx-card-head"><strong>消息构成</strong></div>
      <div class="ctx-grid">
        <div class="ctx-metric"><div class="ctx-metric-val">${msg.user ?? 0}</div><div class="ctx-metric-lab">用户</div></div>
        <div class="ctx-metric"><div class="ctx-metric-val">${msg.assistant ?? 0}</div><div class="ctx-metric-lab">助手</div></div>
        <div class="ctx-metric"><div class="ctx-metric-val">${msg.tool_results ?? 0}</div><div class="ctx-metric-lab">工具结果</div></div>
        <div class="ctx-metric"><div class="ctx-metric-val">${msg.tool_calls ?? 0}</div><div class="ctx-metric-lab">工具调用</div></div>
      </div>
      <div class="ctx-row"><span>消息总数</span><code>${fmtNum(stats.message_count)}</code></div>
      <div class="ctx-row"><span>上下文检查点</span><code>${msg.checkpoints ?? 0} 个压缩摘要</code></div>
    </div>`;

  // ── 7. compaction history ─────────────────────────────────────────────
  const compHtmlHist = compactions.length
    ? `<div class="ctx-card">
        <div class="ctx-card-head"><strong>压缩历史</strong><span class="ctx-badge dim">${stats.compaction_count} 次</span></div>
        ${compactions.slice().reverse().map((c) => `
          <div class="ctx-compact">
            <span class="ctx-compact-time">${new Date(c.ts || 0).toLocaleTimeString()}</span>
            <span class="ctx-compact-flow">${fmtNum(c.before_tokens)} → ${fmtNum(c.after_tokens)}</span>
            <span class="ctx-compact-saved">-${compactNum(Math.max(0, (c.before_tokens || 0) - (c.after_tokens || 0)))}</span>
          </div>`).join('')}
      </div>`
    : '<div class="ctx-card"><div class="ctx-card-head"><strong>压缩历史</strong></div><div class="ctx-foot">本会话还未触发过自动压缩。</div></div>';

  pane.innerHTML = `
    <div class="ctx-toolbar">
      <div class="pane-title">上下文统计</div>
      <button id="btn-reload-context" class="btn ghost small">⟳ 刷新</button>
    </div>
    ${pressureHtml}
    ${compHtml}
    ${trendHtml}
    ${timingHtml}
    ${browserHtml}
    ${usageHtml}
    ${toolHtml}
    ${msgHtml}
    ${compHtmlHist}`;
  const btn = $('#btn-reload-context');
  if (btn) btn.onclick = loadContextStats;
  // Trend-chart mode switch: re-render only this card from the cached payload.
  pane.querySelectorAll('.ctx-trend-mode').forEach((b) => {
    b.onclick = () => {
      ctxTrendMode = b.dataset.mode;
      if (S.contextStats) renderContext(S.contextStats);
    };
  });
  // Context browser: fold / unfold a category.
  pane.querySelectorAll('.ctx-br-head').forEach((h) => {
    h.onclick = () => h.parentElement.classList.toggle('open');
  });
}

// ── git panel (read-only port of dsh-git status/diff/log) ──────────────────
// Every action here only reads repository state; the mutating endpoints
// (stage / commit / push / stash) are intentionally not included yet.
// A future slice will add them behind the approval gate, matching the
// dsh-git NON_GOALS safety boundaries.

// AI draft preferences — localStorage so they survive reloads, like dsh-git.
const GIT_GEN_MODE_KEY = 'rcode.git.generateMode';
const GIT_GEN_LANG_KEY = 'rcode.git.generateLanguage';
const GIT_GEN_LANGS = [
  ['', '跟随仓库'],
  ['Simplified Chinese (简体中文)', '简体中文'],
  ['Traditional Chinese (繁體中文)', '繁體中文'],
  ['English', 'English'],
  ['Japanese (日本語)', '日本語'],
  ['Korean (한국어)', '한국어'],
];
let gitGenMode = localStorage.getItem(GIT_GEN_MODE_KEY) || 'staged';
let gitGenLang = localStorage.getItem(GIT_GEN_LANG_KEY) || '';
if (!['staged', 'unstaged', 'all'].includes(gitGenMode)) gitGenMode = 'staged';
if (!GIT_GEN_LANGS.some(([v]) => v === gitGenLang)) gitGenLang = '';

const GIT_STATUS_ICON = {
  A: '+', M: 'M', D: '−', R: '→', C: '⧉', U: '!', '?': '?',
};

function gitChangeIcon(change) {
  const x = change.x || '.';
  const y = change.y || '.';
  // Priority: index status > worktree status > untracked
  const code = x !== '.' ? x : y !== '.' ? y : '?';
  return GIT_STATUS_ICON[code] || '?';
}

function gitChangeLabel(change) {
  const x = change.x || '.';
  const y = change.y || '.';
  const tags = [];
  if (x === 'A') tags.push('新增');
  else if (x === 'M') tags.push('已暂存');
  else if (x === 'D') tags.push('已删除');
  else if (x === 'R') tags.push('重命名');
  else if (y === 'M') tags.push('已修改');
  else if (y === 'D') tags.push('已删除');
  else if (y === '?') tags.push('未跟踪');
  else if (x !== '.') tags.push('已暂存');
  return tags.join(' · ') || '变更';
}

async function loadGit() {
  const pane = $('#pane-git');
  if (!pane) return;
  try {
    const [status, log] = await Promise.all([
      api('/api/git/status'),
      api('/api/git/log?count=15').catch(() => ({ commits: [] })),
    ]);
    S.gitStatus = status;
    S.gitLog = log.commits || [];
    const badge = $('#badge-git');
    if (badge) badge.textContent = status.dirty || 0;
    renderGit();
  } catch (err) {
    // Not a repository yet: offer a one-click `git init` instead of a dead end.
    if (err.message.includes('不是 git 仓库')) {
      pane.innerHTML = `<div class="pane-empty">当前工作区还不是 git 仓库<br>
        <button class="git-btn primary" id="git-init" title="在工作区根目录执行 git init">git init</button></div>`;
      const badge = $('#badge-git');
      if (badge) badge.textContent = '';
      const initBtn = pane.querySelector('#git-init');
      if (initBtn) initBtn.onclick = async () => {
        gitBusy(initBtn, true);
        try {
          await api('/api/git/init', { method: 'POST', body: JSON.stringify({}) });
          appendNote('git init 完成');
        } catch (e) {
          appendNote(`git init 失败：${e.message}`, 'error');
        } finally {
          await loadGit();
        }
      };
      return;
    }
    pane.innerHTML = `<div class="pane-empty">Git 不可用<br>${esc(err.message)}</div>`;
    const badge = $('#badge-git');
    if (badge) badge.textContent = '';
  }
}

function renderGit() {
  const pane = $('#pane-git');
  const st = S.gitStatus;
  if (!st) return;

  const branch = st.detached
    ? `<span class="git-detached">游离 HEAD</span>`
    : `<strong>${esc(st.branch)}</strong>`;
  const upstream = st.upstream
    ? `<span class="git-upstream">${esc(st.upstream)}${st.ahead ? ` ↑${st.ahead}` : ''}${st.behind ? ` ↓${st.behind}` : ''}</span>`
    : '';
  const oid = st.oid ? `<span class="git-oid" title="${esc(st.oid)}">${esc(st.oid.slice(0, 7))}</span>` : '';

  const statusLine = `
    <div class="git-status-row">
      <span class="git-branch">${branch}</span>${oid}${upstream ? ` <span class="git-sep">·</span> ${upstream}` : ''}
      <span class="git-sep">·</span>
      <span class="git-dirty">${st.dirty ? `${st.dirty} 个文件变更` : '工作区干净'}</span>
      ${st.stashes && st.stashes.length ? `<span class="git-sep">·</span><span class="git-stash">${st.stashes.length} 个储藏</span>` : ''}
      <button class="git-btn git-refresh" id="git-refresh" title="刷新文件状态（重新读取 status / log）">⟳ 刷新</button>
    </div>`;

  const changesHtml = !st.changes.length
    ? '<div class="pane-empty" style="padding:16px 8px;">没有未提交的改动</div>'
    : `<div class="git-changes">${st.changes.map((c) => {
        const icon = gitChangeIcon(c);
        const label = gitChangeLabel(c);
        const iconCls = c.x !== '.' ? 'staged' : c.y === '?' ? 'untracked' : 'modified';
        return `<div class="git-change-row" data-path="${esc(c.path)}" data-orig="${esc(c.origFile || '')}">
          <span class="git-change-icon ${iconCls}">${icon}</span>
          <span class="git-change-path" title="${esc(c.path)}">${esc(c.display || c.path)}</span>
          <span class="git-change-label">${esc(label)}</span>
          <span class="git-change-discard" data-discard="${esc(c.path)}" title="丢弃此文件改动（不可撤销）">✕</span>
        </div>`;
      }).join('')}</div>`;

  const logHtml = !S.gitLog.length
    ? ''
    : `<div class="pane-title">最近提交</div>
       <div class="git-log">${S.gitLog.map((c) => `
         <div class="git-log-row">
           <span class="git-log-sha">${esc(c.sha.slice(0, 7))}</span>
           <span class="git-log-subject">${esc(c.subject)}</span>
           ${c.refs ? `<span class="git-log-refs">${esc(c.refs)}</span>` : ''}
         </div>`).join('')}</div>`;

  const stashesHtml = !st.stashes || !st.stashes.length
    ? ''
    : `<div class="pane-title">储藏 · ${st.stashes.length}</div>
       <div class="git-stashes">${st.stashes.map((s) => `
         <div class="git-stash-row">
           <span class="git-stash-ref">${esc(s.ref)}</span>
           <span class="git-stash-subject">${esc(s.subject)}</span>
           <button class="git-stash-pop" data-pop="${esc(s.ref)}">恢复</button>
         </div>`).join('')}</div>`;

  const hasStaged = st.changes.some((c) => c.x !== '.');
  const genModeOptions = [['staged', '已暂存'], ['unstaged', '未暂存'], ['all', '全部变更']]
    .map(([v, t]) => `<option value="${v}"${v === gitGenMode ? ' selected' : ''}>${t}</option>`).join('');
  const genLangOptions = GIT_GEN_LANGS
    .map(([v, t]) => `<option value="${esc(v)}"${v === gitGenLang ? ' selected' : ''}>${esc(t)}</option>`).join('');
  const commitHtml = `
    <div class="git-commit-card">
      <div class="git-commit-toolbar">
        <button class="git-btn" id="git-stage" ${st.dirty ? '' : 'disabled'}>暂存全部</button>
        <select class="git-select" id="git-gen-mode" title="AI 生成的依据：已暂存 / 未暂存 / 全部变更">${genModeOptions}</select>
        <select class="git-select" id="git-gen-lang" title="提交信息语言">${genLangOptions}</select>
        <button class="git-btn" id="git-generate" title="根据所选改动起草提交信息，只填入输入框，不会自动提交">✨ AI 生成</button>
        <button class="git-btn" id="git-fetch">fetch</button>
        <button class="git-btn" id="git-pull" ${st.upstream ? '' : 'disabled'}>pull</button>
        <button class="git-btn" id="git-push">push</button>
        <button class="git-btn" id="git-remotes" title="管理 remote（查看 / 添加 / 删除）">remote</button>
        <button class="git-btn" id="git-switch">切分支</button>
      </div>
      <textarea id="git-message" class="git-message" rows="3"
        placeholder="提交信息（只提交已暂存内容；Ctrl/Cmd+Enter 提交）"></textarea>
      <div class="git-commit-actions">
        <label class="git-amend-label" title="修改上一次提交（改写历史，推送过需谨慎）">
          <input type="checkbox" id="git-amend" /> 修改上次提交
        </label>
        <button class="git-btn primary" id="git-commit" ${hasStaged ? '' : 'disabled'}>提交</button>
      </div>
    </div>`;

  pane.innerHTML = `
    <div class="pane-title">Git</div>
    ${statusLine}
    ${commitHtml}
    <div class="pane-title">改动 · ${st.dirty} 个文件</div>
    ${changesHtml}
    ${stashesHtml}
    ${logHtml}`;

  bindGitActions(pane);

  // Click a changed file row → fetch diff and show inline.
  pane.querySelectorAll('.git-change-row').forEach((row) => {
    row.onclick = async () => {
      const path = row.dataset.path;
      const orig = row.dataset.orig || undefined;
      // Toggle: clicking again closes the diff.
      if (row.classList.contains('open')) {
        row.classList.remove('open');
        const existing = row.nextElementSibling;
        if (existing && existing.classList.contains('git-diff-panel')) existing.remove();
        return;
      }
      // Close any other open diff first.
      pane.querySelectorAll('.git-change-row.open').forEach((o) => {
        o.classList.remove('open');
        const next = o.nextElementSibling;
        if (next && next.classList.contains('git-diff-panel')) next.remove();
      });
      row.classList.add('open');
      const panel = document.createElement('div');
      panel.className = 'git-diff-panel';
      panel.innerHTML = '<div class="pane-empty">加载 diff…</div>';
      row.after(panel);
      try {
        const qs = new URLSearchParams({ path });
        if (orig) qs.set('orig_path', orig);
        const d = await api(`/api/git/diff?${qs.toString()}`);
        panel.innerHTML = renderGitDiff(d);
        panel._loaded = true;
      } catch (err) {
        panel.innerHTML = `<div class="pane-empty">读取 diff 失败：${esc(err.message)}</div>`;
      }
    };
  });
}

// ── git mutating actions ────────────────────────────────────────────────────
// Every mutating action runs a server-side git command (no shell) and refreshes
// the panel. Destructive ones (discard / push of a just-created branch) ask
// for an explicit window.confirm first. Amending a pushed commit is blocked by
// a read-only check (amend_check) so we never silently rewrite published history.
function gitBusy(btn, on) {
  if (!btn) return;
  btn.disabled = on;
  if (on) { btn.dataset.label = btn.textContent; btn.textContent = '…'; }
  else if (btn.dataset.label) { btn.textContent = btn.dataset.label; }
}

async function gitAct(label, path, body, { confirmText, btn } = {}) {
  if (confirmText && !window.confirm(confirmText)) return;
  gitBusy(btn, true);
  try {
    await api(path, { method: 'POST', body: JSON.stringify(body || {}) });
    appendNote(`${label}完成`);
  } catch (err) {
    // Missing git identity (push precheck `no-identity`, commit precheck
    // `missing-author`): ask the user once, then transparently retry.
    if (err.message === 'no-identity' || err.message === 'missing-author') {
      const saved = await openGitIdentityModal();
      if (saved) return gitAct(label, path, body, { btn });
      appendNote(`${label}已取消：未填写 git 用户信息`, 'error');
    } else if (err.message === 'no-remote') {
      // Push with nothing to push to: let the user add a remote, then retry.
      const added = await openAddRemoteDialog();
      if (added) return gitAct(label, path, body, { btn });
      appendNote(`${label}已取消：未添加 remote`, 'error');
    } else {
      appendNote(`${label}失败：${err.message}`, 'error');
    }
  } finally {
    gitBusy(btn, false);
    await loadGit();
  }
}

// Identity dialog: prefill from any existing config; writing is repo-local
// (`git config --local`), never global/system. Resolves true when saved.
function openGitIdentityModal() {
  return new Promise((resolve) => {
    const overlay = document.createElement('div');
    overlay.className = 'modal';
    overlay.innerHTML = `
      <div class="modal-card" style="width:min(420px,92vw);">
        <div class="modal-head">
          <div>
            <h2>填写 git 用户信息</h2>
            <p>当前仓库没有配置 user.name / user.email，提交与推送需要它。仅写入本仓库（--local）。</p>
          </div>
          <button class="icon-btn" title="关闭">✕</button>
        </div>
        <div class="modal-body">
          <label class="git-remote-row" title="user.name">
            <span class="git-remote-name">用户名</span>
            <input type="text" id="git-identity-name" class="git-select" placeholder="例如 your-name" style="flex:1;" />
          </label>
          <label class="git-remote-row" title="user.email">
            <span class="git-remote-name">邮箱</span>
            <input type="text" id="git-identity-email" class="git-select" placeholder="例如 you@example.com" style="flex:1;" />
          </label>
          <div class="git-remote-hint">两项都会保存到当前仓库的本地 git 配置。</div>
        </div>
        <div class="modal-foot">
          <div style="display:flex;gap:8px;">
            <button class="git-btn" id="git-identity-cancel">取消</button>
            <button class="git-btn primary" id="git-identity-save">保存并继续</button>
          </div>
        </div>
      </div>`;
    document.body.appendChild(overlay);
    const nameEl = overlay.querySelector('#git-identity-name');
    const emailEl = overlay.querySelector('#git-identity-email');
    const saveBtn = overlay.querySelector('#git-identity-save');
    const close = (ok) => { overlay.remove(); resolve(ok); };
    overlay.querySelector('.icon-btn').onclick = () => close(false);
    overlay.querySelector('#git-identity-cancel').onclick = () => close(false);
    overlay.onclick = (e) => { if (e.target === overlay) close(false); };
    api('/api/git/identity').then((id) => {
      if (id.name) nameEl.value = id.name;
      if (id.email) emailEl.value = id.email;
    }).catch(() => {});
    saveBtn.onclick = async () => {
      const name = nameEl.value.trim();
      const email = emailEl.value.trim();
      if (!name || !email) { appendNote('用户名和邮箱都不能为空', 'error'); return; }
      saveBtn.disabled = true;
      saveBtn.textContent = '保存中…';
      try {
        await api('/api/git/identity', { method: 'POST', body: JSON.stringify({ name, email }) });
        appendNote('git 用户信息已保存（--local）');
        close(true);
      } catch (err) {
        appendNote(`保存失败：${err.message}`, 'error');
        saveBtn.disabled = false;
        saveBtn.textContent = '保存并继续';
      }
    };
  });
}

// Add-remote dialog: name + URL. Resolves {name, url} on success, null on
// cancel. Used both standalone (push without any remote) and inside the
// remote manager.
function openAddRemoteDialog() {
  return new Promise((resolve) => {
    const overlay = document.createElement('div');
    overlay.className = 'modal';
    overlay.innerHTML = `
      <div class="modal-card" style="width:min(460px,92vw);">
        <div class="modal-head">
          <div>
            <h2>添加 remote</h2>
            <p>例如 name 填 origin，URL 填 https://github.com/user/repo.git</p>
          </div>
          <button class="icon-btn" title="关闭">✕</button>
        </div>
        <div class="modal-body">
          <label class="git-remote-row" title="remote 名称">
            <span class="git-remote-name">名称</span>
            <input type="text" id="git-remote-new-name" class="git-select" placeholder="origin" style="flex:1;" />
          </label>
          <label class="git-remote-row" title="remote URL">
            <span class="git-remote-name">URL</span>
            <input type="text" id="git-remote-new-url" class="git-select" placeholder="https://… 或 git@…" style="flex:1;" />
          </label>
        </div>
        <div class="modal-foot">
          <div style="display:flex;gap:8px;">
            <button class="git-btn" id="git-remote-new-cancel">取消</button>
            <button class="git-btn primary" id="git-remote-new-save">添加</button>
          </div>
        </div>
      </div>`;
    document.body.appendChild(overlay);
    const nameEl = overlay.querySelector('#git-remote-new-name');
    const urlEl = overlay.querySelector('#git-remote-new-url');
    const saveBtn = overlay.querySelector('#git-remote-new-save');
    const close = (val) => { overlay.remove(); resolve(val); };
    overlay.querySelector('.icon-btn').onclick = () => close(null);
    overlay.querySelector('#git-remote-new-cancel').onclick = () => close(null);
    overlay.onclick = (e) => { if (e.target === overlay) close(null); };
    saveBtn.onclick = async () => {
      const name = nameEl.value.trim();
      const url = urlEl.value.trim();
      if (!name || !url) { appendNote('remote 名称和 URL 都不能为空', 'error'); return; }
      saveBtn.disabled = true;
      saveBtn.textContent = '添加中…';
      try {
        await api('/api/git/remotes', { method: 'POST', body: JSON.stringify({ name, url }) });
        appendNote(`已添加 remote ${name}`);
        close({ name, url });
      } catch (err) {
        appendNote(`添加 remote 失败：${err.message}`, 'error');
        saveBtn.disabled = false;
        saveBtn.textContent = '添加';
      }
    };
  });
}

// Remote manager: list all remotes with per-row delete, plus an add form.
// Refreshes in place; the surrounding git panel reloads after close.
async function openRemoteManager() {
  const overlay = document.createElement('div');
  overlay.className = 'modal';
  overlay.innerHTML = `
    <div class="modal-card" style="width:min(520px,92vw);">
      <div class="modal-head">
        <div>
          <h2>管理 remote</h2>
          <p>查看、添加或删除本仓库的远程仓库配置</p>
        </div>
        <button class="icon-btn" title="关闭">✕</button>
      </div>
      <div class="modal-body">
        <div class="git-remote-list" id="git-remote-mgr-list"></div>
        <div style="display:flex;gap:8px;margin-top:10px;">
          <input type="text" id="git-remote-mgr-name" class="git-select" placeholder="名称（如 origin）" style="flex:1;" />
          <input type="text" id="git-remote-mgr-url" class="git-select" placeholder="URL（https://… 或 git@…）" style="flex:2;" />
          <button class="git-btn primary" id="git-remote-mgr-add">添加</button>
        </div>
      </div>
      <div class="modal-foot">
        <button class="git-btn" id="git-remote-mgr-close">关闭</button>
      </div>
    </div>`;
  document.body.appendChild(overlay);
  const close = () => { overlay.remove(); loadGit(); };
  overlay.querySelector('.icon-btn').onclick = close;
  overlay.querySelector('#git-remote-mgr-close').onclick = close;
  const listEl = overlay.querySelector('#git-remote-mgr-list');
  const nameEl = overlay.querySelector('#git-remote-mgr-name');
  const urlEl = overlay.querySelector('#git-remote-mgr-url');
  const addBtn = overlay.querySelector('#git-remote-mgr-add');

  const refresh = async () => {
    let remotes = [];
    try {
      remotes = (await api('/api/git/remotes')).remotes || [];
    } catch (err) {
      listEl.innerHTML = `<div class="pane-empty">读取 remote 失败：${esc(err.message)}</div>`;
      return;
    }
    if (!remotes.length) {
      listEl.innerHTML = '<div class="pane-empty">还没有 remote，在下方添加一个</div>';
      return;
    }
    listEl.innerHTML = remotes.map((r) => `
      <div class="git-remote-row">
        <span class="git-remote-name">${esc(r.name)}</span>
        <span class="git-remote-url" title="${esc(r.url)}" style="flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;opacity:.8;">${esc(r.url)}</span>
        <button class="git-btn git-remote-del" data-name="${esc(r.name)}" title="删除此 remote">删除</button>
      </div>`).join('');
    listEl.querySelectorAll('.git-remote-del').forEach((btn) => {
      btn.onclick = async () => {
        const name = btn.dataset.name;
        if (!window.confirm(`删除 remote「${name}」？此操作只移除本地配置，不影响远端仓库。`)) return;
        btn.disabled = true;
        try {
          await api('/api/git/remote-remove', { method: 'POST', body: JSON.stringify({ name }) });
          appendNote(`已删除 remote ${name}`);
        } catch (err) {
          appendNote(`删除 remote 失败：${err.message}`, 'error');
        }
        await refresh();
      };
    });
  };

  addBtn.onclick = async () => {
    const name = nameEl.value.trim();
    const url = urlEl.value.trim();
    if (!name || !url) { appendNote('remote 名称和 URL 都不能为空', 'error'); return; }
    addBtn.disabled = true;
    addBtn.textContent = '添加中…';
    try {
      await api('/api/git/remotes', { method: 'POST', body: JSON.stringify({ name, url }) });
      appendNote(`已添加 remote ${name}`);
      nameEl.value = '';
      urlEl.value = '';
    } catch (err) {
      appendNote(`添加 remote 失败：${err.message}`, 'error');
    } finally {
      addBtn.disabled = false;
      addBtn.textContent = '添加';
      await refresh();
    }
  };

  await refresh();
}

function bindGitActions(pane) {
  const $id = (id) => pane.querySelector(`#${id}`);

  // Manual refresh: re-read status + log. loadGit() re-renders the pane, so
  // the busy state disappears with the old DOM — no explicit reset needed.
  const refreshBtn = $id('git-refresh');
  if (refreshBtn) refreshBtn.onclick = async (e) => {
    gitBusy(e.target, true);
    await loadGit();
  };

  $id('git-stage').onclick = (e) => gitAct('暂存', '/api/git/stage', {}, { btn: e.target });

  // AI draft: fill the textarea only — never auto-commit. Preferences persist
  // across reloads; the draft is generated from the selected diff scope.
  const genModeEl = $id('git-gen-mode');
  const genLangEl = $id('git-gen-lang');
  const genBtn = $id('git-generate');
  genModeEl.onchange = () => {
    gitGenMode = genModeEl.value;
    localStorage.setItem(GIT_GEN_MODE_KEY, gitGenMode);
  };
  genLangEl.onchange = () => {
    gitGenLang = genLangEl.value;
    localStorage.setItem(GIT_GEN_LANG_KEY, gitGenLang);
  };
  genBtn.onclick = async () => {
    const original = '✨ AI 生成';
    genBtn.disabled = true;
    genBtn.textContent = '生成中…';
    try {
      const body = { mode: gitGenMode };
      if (gitGenLang) body.language = gitGenLang;
      const res = await api('/api/git/generate-message', {
        method: 'POST', body: JSON.stringify(body),
      });
      const message = String(res.message || '').trim();
      if (!message) throw new Error('模型未返回提交信息');
      $id('git-message').value = message;
      appendNote('AI 提交信息已填入输入框，请确认后再提交');
    } catch (err) {
      appendNote(`AI 生成失败：${err.message}`, 'error');
    } finally {
      genBtn.disabled = false;
      genBtn.textContent = original;
    }
  };

  $id('git-fetch').onclick = (e) => gitAct('fetch', '/api/git/fetch', {}, { btn: e.target });
  const remotesBtn = $id('git-remotes');
  if (remotesBtn) remotesBtn.onclick = () => openRemoteManager();
  $id('git-pull').onclick = (e) => gitAct('pull', '/api/git/pull', {}, {
    confirmText: 'pull 使用 --ff-only，不会产生合并提交。继续？',
    btn: e.target,
  });
  $id('git-push').onclick = (e) => {
    const st = S.gitStatus || {};
    const remotes = st.remotes || [];
    // Multiple remotes: let the user pick which ones to push to. A single
    // remote (or none) keeps the old one-click flow.
    if (remotes.length > 1) { openRemotePushPicker(); return; }
    const noUpstream = !st.upstream;
    gitAct('推送', '/api/git/push', {}, {
      confirmText: noUpstream
        ? '当前分支没有上游，将创建远端分支并设置跟踪（git push --set-upstream）。继续？'
        : undefined,
      btn: e.target,
    });
  };

  // Commit: only what is already staged; Ctrl/Cmd+Enter in the textarea.
  const commitBtn = $id('git-commit');
  const messageEl = $id('git-message');
  const amendEl = $id('git-amend');
  const doCommit = () => {
    const amend = amendEl.checked;
    gitAct(amend ? '修改上次提交' : '提交', '/api/git/commit',
      { message: messageEl.value, amend }, { btn: commitBtn })
      .then(() => { messageEl.value = ''; amendEl.checked = false; });
  };
  commitBtn.onclick = doCommit;
  messageEl.onkeydown = (e) => {
    if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); doCommit(); }
  };
  // Switching amend on pre-fills the last commit message after a pushed-check.
  amendEl.onchange = async () => {
    if (!amendEl.checked) return;
    try {
      const check = await api('/api/git/amend-check');
      if (check.pushed) {
        const refs = (check.refs || []).join('、');
        const ok = window.confirm(
          `上次提交已推送到 ${refs || '远程'}。修改后推送需要 force push，多数仓库会拒绝。仍要修改？`);
        if (!ok) { amendEl.checked = false; return; }
      }
      const hm = await api('/api/git/head-message');
      if (hm.message && !messageEl.value.trim()) messageEl.value = hm.message;
      commitBtn.disabled = false;
    } catch (err) {
      appendNote(`读取上次提交失败：${err.message}`, 'error');
      amendEl.checked = false;
    }
  };

  // Discard one path (irreversible) — stopPropagation so it doesn't open the diff.
  pane.querySelectorAll('.git-change-discard').forEach((btn) => {
    btn.onclick = (e) => {
      e.stopPropagation();
      const path = btn.dataset.discard;
      gitAct('丢弃', '/api/git/discard', { path }, {
        confirmText: `丢弃「${path}」的改动？此操作不可撤销。`,
      });
    };
  });

  // Stash pop one entry.
  pane.querySelectorAll('.git-stash-pop').forEach((btn) => {
    btn.onclick = () => {
      gitAct('恢复储藏', '/api/git/stash-pop', { ref_: btn.dataset.pop }, { btn });
    };
  });

  // Branch switcher: prompt-driven, keeps the panel lightweight.
  const switchBtn = $id('git-switch');
  if (switchBtn) switchBtn.onclick = () => openBranchSwitcher();
}

// Push to multiple remotes: checkbox picker over `git remote` names, reusing
// the modal styles. Branch without upstream → --set-upstream per selected
// remote (server-side). Per-remote results are shown in the notes toast.
function openRemotePushPicker() {
  const st = S.gitStatus || {};
  const remotes = st.remotes || [];
  if (!remotes.length) { appendNote('没有可用的 remote', 'error'); return; }
  const upstream = st.upstream;
  const options = remotes.map((r) => `
    <label class="git-remote-row" title="推送到 ${esc(r)}">
      <input type="checkbox" class="git-remote-check" value="${esc(r)}" checked />
      <span class="git-remote-name">${esc(r)}</span>
      ${r === (upstream || '').split('/')[0] ? '<span class="git-remote-up">上游</span>' : ''}
    </label>`).join('');
  const overlay = document.createElement('div');
  overlay.className = 'modal';
  overlay.innerHTML = `
    <div class="modal-card" style="width:min(420px,92vw);">
      <div class="modal-head">
        <div>
          <h2>推送到远程</h2>
          <p>分支 ${esc(st.branch || '')}${upstream ? `（当前上游 ${esc(upstream)}）` : '（无上游，将设置跟踪）'} · 选择要推送的 remote，可多选</p>
        </div>
        <button class="icon-btn" title="关闭">✕</button>
      </div>
      <div class="modal-body">
        <div class="git-remote-list">${options}</div>
        <div class="git-remote-hint">将逐个推送所选 remote，其中一个失败不影响其他。</div>
      </div>
      <div class="modal-foot">
        <span class="git-remote-count"></span>
        <div style="display:flex;gap:8px;">
          <button class="git-btn" id="git-remote-cancel">取消</button>
          <button class="git-btn primary" id="git-remote-go">推送</button>
        </div>
      </div>
    </div>`;
  document.body.appendChild(overlay);
  const close = () => overlay.remove();
  overlay.querySelector('.icon-btn').onclick = close;
  overlay.onclick = (e) => { if (e.target === overlay) close(); };
  const checks = Array.from(overlay.querySelectorAll('.git-remote-check'));
  const countEl = overlay.querySelector('.git-remote-count');
  const syncCount = () => {
    const n = checks.filter((c) => c.checked).length;
    countEl.textContent = `已选 ${n}/${remotes.length} 个 remote`;
    overlay.querySelector('#git-remote-go').disabled = !n;
  };
  checks.forEach((c) => { c.onchange = syncCount; });
  syncCount();
  overlay.querySelector('#git-remote-cancel').onclick = close;
  overlay.querySelector('#git-remote-go').onclick = async () => {
    const picked = checks.filter((c) => c.checked).map((c) => c.value);
    const goBtn = overlay.querySelector('#git-remote-go');
    goBtn.disabled = true;
    goBtn.textContent = '推送中…';
    try {
      const res = await api('/api/git/push', { method: 'POST', body: JSON.stringify({ remotes: picked }) });
      const results = res.results || [];
      const failed = results.filter((r) => !r.ok);
      if (failed.length) {
        appendNote(`推送部分失败：${failed.map((r) => `${r.remote}（${r.message}）`).join('；')}`, 'error');
      } else {
        appendNote(`已推送到 ${picked.join('、')}`);
      }
      close();
    } catch (err) {
      if (err.message === 'no-identity') {
        const saved = await openGitIdentityModal();
        if (saved) {
          goBtn.disabled = false;
          goBtn.textContent = '推送';
          goBtn.onclick(); // auto-retry with the same remotes
          return;
        }
        appendNote('推送已取消：未填写 git 用户信息', 'error');
        close();
      } else {
        appendNote(`推送失败：${err.message}`, 'error');
        goBtn.disabled = false;
        goBtn.textContent = '推送';
      }
    } finally {
      await loadGit();
    }
  };
}

async function openBranchSwitcher() {
  let data;
  try {
    data = await api('/api/git/branches');
  } catch (err) {
    appendNote(`读取分支失败：${err.message}`, 'error');
    return;
  }
  const name = window.prompt(
    '输入要切换的分支名，或以 origin/ 开头的远端引用（将新建跟踪分支）：\n\n'
    + '本地分支：\n' + (data.local || []).map((b) => (b.current ? '• ' : '  ') + b.name).join('\n')
    + '\n\n远端引用：\n' + (data.remote || []).map((b) => '  ' + b.name).join('\n'),
    (data.local || []).find((b) => !b.current)?.name || '');
  if (!name || !name.trim()) return;
  const target = name.trim();
  const st = S.gitStatus || {};
  if (st.dirty && !window.confirm('有未提交的改动，切换可能冲突。仍要切换？')) return;
  gitAct('切换分支', '/api/git/checkout', { target });
}

function parseDiffLines(diffText) {
  if (!diffText) return [];
  const lines = diffText.split('\n');
  const out = [];
  let inHunk = false;
  for (const line of lines) {
    if (line.startsWith('@@')) {
      inHunk = true;
      out.push({ type: 'hunk', marker: '', text: line });
      continue;
    }
    if (!inHunk) continue; // skip ---/+++ headers
    if (line.startsWith('+')) out.push({ type: 'add', marker: '+', text: line.slice(1) });
    else if (line.startsWith('-')) out.push({ type: 'del', marker: '−', text: line.slice(1) });
    else if (line.startsWith('\\')) out.push({ type: 'meta', marker: '\\', text: line });
    else out.push({ type: 'ctx', marker: ' ', text: line });
  }
  return out;
}

function renderGitDiff(data) {
  const wt = data.worktree || {};
  const idx = data.index || {};
  const wtLines = parseDiffLines(wt.diff || '');
  const idxLines = parseDiffLines(idx.diff || '');
  const sections = [];
  if (wt.binary || idx.binary) {
    return '<div class="pane-empty">二进制文件，不显示 diff</div>';
  }
  if (idxLines.length) {
    sections.push(`<div class="git-diff-head">已暂存（staged）</div>` + idxLines.map((l) =>
      `<div class="diff-line ${esc(l.type)}"><span class="mk">${esc(l.marker)}</span><span>${esc(l.text)}</span></div>`
    ).join(''));
  }
  if (wtLines.length) {
    sections.push(`<div class="git-diff-head">${data.untracked ? '未跟踪文件' : '未暂存（unstaged）'}</div>` + wtLines.map((l) =>
      `<div class="diff-line ${esc(l.type)}"><span class="mk">${esc(l.marker)}</span><span>${esc(l.text)}</span></div>`
    ).join(''));
  }
  if (!sections.length) {
    return '<div class="pane-empty">无内容差异</div>';
  }
  return sections.join('');
}

// ── benchmark evaluation pane ────────────────────────────────────────────────
// Dataset management (xlsx upload), run orchestration and result review.
// The backend does the heavy lifting; this pane polls run status and renders.

S.bench = { datasets: [], runs: [], models: [], detail: null, detailCases: null, compare: new Set(), pollTimer: null, cmp: null };

function benchStatusText(status) {
  return status === 'running' ? '执行中' : status === 'done' ? '已完成' : status === 'error' ? '异常终止' : status;
}
function benchPassedText(p) {
  return p === 1 || p === true ? '通过' : p === 0 || p === false ? '未通过' : '待人工';
}
function benchPassedClass(p) {
  return p === 1 || p === true ? 'b-ok' : p === 0 || p === false ? 'b-fail' : 'b-pend';
}

async function loadBench() {
  const pane = $('#pane-bench');
  if (!pane) return;
  try {
    const [ds, runs] = await Promise.all([api('/api/bench/datasets'), api('/api/bench/runs')]);
    S.bench.datasets = ds.datasets || [];
    S.bench.runs = runs.runs || [];
    renderBench();
    pollRunningBench();
  } catch (err) {
    pane.innerHTML = `<div class="pane-empty">评测数据加载失败：${esc(err.message)}</div>`;
  }
}

// While any run is executing, poll its detail every 3 s so the pane keeps up.
function pollRunningBench() {
  if (S.bench.pollTimer) { clearTimeout(S.bench.pollTimer); S.bench.pollTimer = null; }
  const running = S.bench.runs.find((r) => r.status === 'running');
  if (!running) return;
  S.bench.pollTimer = setTimeout(async () => {
    if (S.tab !== 'bench') return;
    if (S.bench.detail && S.bench.detail.run && S.bench.detail.run.status === 'running'
        && S.bench.detail.run.id === running.id) {
      await openBenchRun(running.id, true);
    }
    await loadBench();
  }, 3000);
}

function renderBench() {
  const pane = $('#pane-bench');
  if (!pane) return;
  const datasets = S.bench.datasets.map((d) => `
    <div class="bench-row" data-id="${esc(d.id)}">
      <span class="bench-name">${esc(d.name)}</span>
      <span class="bench-meta">${d.case_count} 例 · ${esc(d.source_file || '')}</span>
      <button class="bench-btn" data-act="cases" data-id="${esc(d.id)}">用例</button>
      <a class="bench-btn" href="/api/bench/datasets/${encodeURIComponent(d.id)}/export" title="导出为 xlsx，可编辑后重新上传">导出</a>
      <button class="bench-btn" data-act="run" data-id="${esc(d.id)}">运行</button>
      <button class="bench-btn danger" data-act="del-ds" data-id="${esc(d.id)}">删除</button>
    </div>`).join('');

  const runs = S.bench.runs.map((r) => {
    const checked = S.bench.compare.has(r.id) ? 'checked' : '';
    const rate = r.done > 0 ? ` · ${((r.passed / r.done) * 100).toFixed(1)}%` : '';
    const cfg = parseBenchJson(r.config_json);
    const model = cfg.model_name || cfg.model || '';
    return `
    <div class="bench-row" data-id="${esc(r.id)}">
      <input type="checkbox" class="bench-cmp" data-id="${esc(r.id)}" ${checked} title="选中用于对比">
      <span class="bench-name">${esc(r.name)}</span>
      <span class="bench-tag">${esc(model)}</span>
      ${cfg.variant_label && cfg.variant_label !== '当前版本' ? `<span class="bench-tag var">${esc(cfg.variant_label)}</span>` : ''}
      <span class="bench-meta">${benchStatusText(r.status)} · ${r.passed}/${r.done}/${r.total}${rate}</span>
      <button class="bench-btn" data-act="detail" data-id="${esc(r.id)}">详情</button>
      <a class="bench-btn" href="/api/bench/runs/${encodeURIComponent(r.id)}/export">导出</a>
      <button class="bench-btn danger" data-act="del-run" data-id="${esc(r.id)}">删除</button>
    </div>`;
  }).join('');

  const cmp = [...S.bench.compare];
  const cmpBtn = cmp.length >= 1
    ? `<button class="bench-btn primary" data-act="preview">对比预览（${cmp.length}）</button>
       ${cmp.length >= 2 ? `<button class="bench-btn" data-act="compare">对比导出 xlsx</button>` : ''}`
    : `<span class="bench-meta">勾选运行后可对比不同模型的效果</span>`;

  pane.innerHTML = `
    <div class="pane-title">基准评测</div>
    <div class="bench-block">
      <div class="bench-sub">数据集</div>
      <label class="bench-btn primary bench-upload">上传 .xlsx 数据集
        <input type="file" id="bench-file" accept=".xlsx" style="display:none">
      </label>
      <a class="bench-btn" href="/api/bench/datasets/template" title="下载带表头与判分说明的空白模板">下载模板</a>
      <span class="bench-meta">首列需含「提示词」表头；可选列：名称 / 期望 / 判分 / 备注</span>
      ${datasets || '<div class="pane-empty small">还没有数据集</div>'}
    </div>
    <div class="bench-block">
      <div class="bench-sub">运行记录</div>
      ${cmpBtn}
      ${runs || '<div class="pane-empty small">还没有运行记录</div>'}
    </div>
    <div id="bench-detail"></div>`;

  const file = $('#bench-file');
  if (file) file.onchange = () => benchUpload(file);
  pane.querySelectorAll('.bench-btn[data-act]').forEach((btn) => { btn.onclick = () => benchAction(btn); });
  pane.querySelectorAll('.bench-cmp').forEach((box) => {
    box.onchange = () => {
      if (box.checked) S.bench.compare.add(box.dataset.id); else S.bench.compare.delete(box.dataset.id);
      renderBench();
    };
  });
  if (S.bench.detail) renderBenchDetail();
}

async function benchUpload(input) {
  const f = input.files && input.files[0];
  if (!f) return;
  const pane = $('#pane-bench');
  try {
    const dataUrl = await new Promise((res, rej) => {
      const rd = new FileReader();
      rd.onload = () => res(rd.result);
      rd.onerror = () => rej(new Error('读取文件失败'));
      rd.readAsDataURL(f);
    });
    const dataB64 = String(dataUrl).split(',')[1] || '';
    await api('/api/bench/datasets', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ filename: f.name, data_b64: dataB64 }),
    });
    await loadBench();
  } catch (err) {
    alert(`上传失败：${err.message}`);
    if (pane && !pane.querySelector('#bench-file')) renderBench();
  }
}

async function benchAction(btn) {
  const id = btn.dataset.id;
  try {
    switch (btn.dataset.act) {
      case 'cases': {
        const d = await api(`/api/bench/datasets/${encodeURIComponent(id)}`);
        S.bench.detail = { kind: 'dataset', dataset: d.dataset, cases: d.cases };
        renderBenchDetail();
        break;
      }
      case 'run': await benchRunDialog(id); break;
      case 'preview': await benchPreviewCompare(); break;
      case 'detail': await openBenchRun(id); break;
      case 'del-ds':
        if (!confirm('删除该数据集及其全部用例？（已有运行记录保留）')) return;
        await api(`/api/bench/datasets/${encodeURIComponent(id)}`, { method: 'DELETE' });
        await loadBench();
        break;
      case 'del-run':
        if (!confirm('删除该运行及其全部结果？')) return;
        await api(`/api/bench/runs/${encodeURIComponent(id)}`, { method: 'DELETE' });
        if (S.bench.detail && S.bench.detail.run && S.bench.detail.run.id === id) S.bench.detail = null;
        await loadBench();
        break;
      case 'compare': await benchCompareExport(); break;
    }
  } catch (err) {
    alert(`操作失败：${err.message}`);
  }
}

// Run dialog: choose models and (optionally) which skill / MCP versions to
// evaluate. Runs are created for every (model × version combination), so the
// comparison lines up "model A + skill v2" against "model A + skill v3".
async function benchRunDialog(datasetId) {
  const dataset = S.bench.datasets.find((d) => d.id === datasetId);
  let data;
  let caps;
  try {
    [data, caps] = await Promise.all([api('/api/bench/models'), api('/api/bench/capabilities')]);
  } catch (err) {
    alert(`加载模型/能力列表失败：${err.message}`);
    return;
  }
  const models = data.models || [];
  const active = models.find((m) => m.active);
  const capsList = [...(caps.skills || []), ...(caps.mcp_servers || [])].filter((c) => (c.versions || []).length > 0);
  const box = $('#bench-detail');
  if (!box) return;
  box.innerHTML = `
    <div class="bench-sub">运行「${esc(dataset ? dataset.name : datasetId)}」</div>
    <div class="bench-run-dialog">
      <div class="bench-meta">选择要评测的模型（可多选）：</div>
      ${models.map((m) => `
        <label class="bench-model-opt">
          <input type="checkbox" class="bench-model" value="${esc(m.id)}" ${m === active ? 'checked' : ''}>
          <span>${esc(m.name)}</span>
          <span class="bench-meta">${esc(m.provider)} · ${esc(m.model_id)}${m.active ? ' · 当前' : ''}</span>
        </label>`).join('') || '<div class="pane-empty small">没有已启用的模型</div>'}

      <div class="bench-meta">对比版本（可选）：选择一项能力，勾选多个版本即会为每个版本各跑一次；不选则使用当前版本。</div>
      ${capsList.length ? `
        <select id="bench-cap-pick" class="bench-select">
          <option value="">＋ 添加要对比版本的能力…</option>
          ${capsList.map((c) => `<option value="${esc(c.kind + '|' + c.id)}">${c.kind === 'skill' ? '技能' : 'MCP'} · ${esc(c.name)}（当前 v${c.active_version}，${esc(c.origin)}）</option>`).join('')}
        </select>
        <div id="bench-variants"></div>` : '<div class="pane-empty small">没有带版本历史的能力；在设置里编辑技能/MCP 后才会产生版本。</div>'}

      <label class="bench-meta">运行名称前缀（可选）
        <input id="bench-run-name" type="text" placeholder="留空自动命名：数据集 · 模型 · 版本 · 时间"></label>
      <div class="bench-manual">
        <button class="bench-btn primary" data-act="run-go">开始运行</button>
        <button class="bench-btn" data-act="run-cancel">取消</button>
      </div>
    </div>`;

  // Selected capabilities and, for each, the versions chosen for comparison.
  const picked = new Map(); // key -> {cap, versions:Set<number>, baseline:boolean}
  const renderVariants = () => {
    const host = $('#bench-variants');
    if (!host) return;
    if (!picked.size) { host.innerHTML = ''; return; }
    host.innerHTML = [...picked.entries()].map(([key, p]) => {
      const cur = p.cap.active_version;
      const opts = p.cap.versions.map((v) => {
        const lab = `v${v.version}${v.version === cur ? '（当前）' : ''}`;
        return `<label class="bench-ver-opt">
          <input type="checkbox" class="bench-ver" data-key="${esc(key)}" value="${v.version}" ${p.versions.has(v.version) ? 'checked' : ''}>
          <span>${lab}</span>
          <span class="bench-meta">${esc(v.note || '')}${v.created_by ? ' · ' + esc(v.created_by) : ''}</span>
        </label>`;
      }).join('');
      return `
        <div class="bench-cap-box">
          <div class="bench-cap-head">
            <b>${p.cap.kind === 'skill' ? '技能' : 'MCP'} · ${esc(p.cap.name)}</b>
            <button class="bench-btn danger" data-remove="${esc(key)}">移除</button>
          </div>
          <label class="bench-model-opt">
            <input type="checkbox" class="bench-baseline" data-key="${esc(key)}" ${p.baseline ? 'checked' : ''}>
            <span>同时跑“当前版本 v${cur}”作为基准</span>
          </label>
          <div class="bench-meta">勾选要对比的版本：</div>
          ${opts}
        </div>`;
    }).join('');
    host.querySelectorAll('.bench-ver').forEach((el) => {
      el.onchange = () => {
        const p = picked.get(el.dataset.key);
        if (el.checked) p.versions.add(Number(el.value)); else p.versions.delete(Number(el.value));
      };
    });
    host.querySelectorAll('.bench-baseline').forEach((el) => {
      el.onchange = () => { picked.get(el.dataset.key).baseline = el.checked; };
    });
    host.querySelectorAll('[data-remove]').forEach((el) => {
      el.onclick = () => { picked.delete(el.dataset.remove); renderVariants(); };
    });
  };
  const pickSel = $('#bench-cap-pick');
  if (pickSel) {
    pickSel.onchange = () => {
      const key = pickSel.value;
      if (!key) return;
      const [kind, id] = key.split('|');
      const cap = capsList.find((c) => c.kind === kind && c.id === id);
      if (cap) {
        // One capability at a time: mixing two pins would multiply the run
        // count and make a pass-rate change impossible to attribute.
        picked.clear();
        picked.set(key, { cap, versions: new Set(), baseline: true });
      }
      pickSel.value = '';
      renderVariants();
    };
  }

  box.querySelector('[data-act="run-cancel"]').onclick = () => { S.bench.detail = null; renderBench(); };
  box.querySelector('[data-act="run-go"]').onclick = async () => {
    const modelIds = [...box.querySelectorAll('.bench-model:checked')].map((b) => b.value);
    if (!modelIds.length) { alert('请至少选择一个模型'); return; }
    const variants = buildBenchVariants(picked);
    if (variants === null) { alert('请至少为一个能力勾选一个版本'); return; }
    const prefix = ($('#bench-run-name') || {}).value || '';
    const name = modelIds.length === 1 && variants.length <= 1 && prefix.trim()
      ? `${prefix.trim()} · ${models.find((m) => m.id === modelIds[0]).name}`
      : undefined;
    try {
      const res = await api('/api/bench/runs', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ dataset_id: datasetId, name, model_ids: modelIds, variants }),
      });
      S.bench.detail = null;
      await loadBench();
      if (res.ids && res.ids.length) await openBenchRun(res.ids[0]);
    } catch (err) { alert(`启动失败：${err.message}`); }
  };
}

// Turn the picked capability into the API's `variants` list. Only one
// capability is compared per batch, so every run differs from the baseline in
// exactly one way and the comparison stays attributable ("this run only
// changed skill git to v3").
function buildBenchVariants(picked) {
  const [p] = picked.values();
  if (!p) return [];
  const cur = p.cap.active_version;
  const kindLabel = p.cap.kind === 'skill' ? '技能' : 'MCP';
  const out = [];
  if (p.baseline) {
    out.push({
      label: `${kindLabel} ${p.cap.name} v${cur}（基准）`,
      pins: [{ kind: p.cap.kind, id: p.cap.id, version: cur }],
    });
  }
  for (const v of [...p.versions].sort((a, b) => a - b)) {
    if (v === cur) continue; // the baseline already covers it
    out.push({
      label: `${kindLabel} ${p.cap.name} v${v}`,
      pins: [{ kind: p.cap.kind, id: p.cap.id, version: v }],
    });
  }
  return out.length ? out : null;
}

// In-page comparison of the checked runs: pass rate, tokens, latency, tools.
async function benchPreviewCompare() {
  const ids = [...S.bench.compare];
  if (!ids.length) { alert('请至少勾选一个运行'); return; }
  try {
    S.bench.cmp = await api('/api/bench/compare', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ run_ids: ids, preview: true }),
    });
    S.bench.detail = { kind: 'compare', ids };
    renderBenchDetail();
  } catch (err) { alert(`对比加载失败：${err.message}`); }
}

async function openBenchRun(id, silent) {
  try {
    const d = await api(`/api/bench/runs/${encodeURIComponent(id)}`);
    S.bench.detail = { kind: 'run', run: d.run, results: d.results };
    renderBenchDetail();
  } catch (err) {
    if (!silent) alert(`加载运行详情失败：${err.message}`);
  }
}

function parseBenchJson(v) {
  if (!v) return {};
  if (typeof v === 'object') return v;
  try { return JSON.parse(v) || {}; } catch { return {}; }
}

function benchRunSummary(run) {
  const cfg = parseBenchJson(run.config_json);
  const caps = parseBenchJson(run.capabilities_json);
  const pending = Math.max(0, run.done - run.passed - run.failed);
  const rate = run.done > 0 ? `（${((run.passed / run.done) * 100).toFixed(1)}%）` : '';
  return `
    <div class="bench-grid">
      <span>状态</span><b>${benchStatusText(run.status)}</b>
      <span>模型</span><b>${esc(cfg.model_name || cfg.model || '-')}</b>
      <span>模型ID</span><b>${esc(cfg.model || '-')}</b>
      <span>角色</span><b>${esc(cfg.role || '-')}</b>
      <span>数据集</span><b>${esc(run.dataset_name)}</b>
      <span>版本变体</span><b>${esc(cfg.variant_label || '当前版本')}</b>
      <span>技能</span><b>${esc(capVersionText(caps.skills_detail || caps.skills))}</b>
      <span>MCP</span><b>${esc(capVersionText(caps.mcp_detail || caps.mcp_servers))}</b>
      <span>通过 / 未通过 / 待人工</span><b>${run.passed} / ${run.failed} / ${pending}</b>
      <span>已执行 / 总数</span><b>${run.done} / ${run.total} ${rate}</b>
      ${run.error ? `<span>错误</span><b class="b-fail">${esc(run.error)}</b>` : ''}
    </div>`;
}

// Token / latency statistics aggregated over the run's result rows.
function benchUsageTotals(results) {
  const t = { input: 0, output: 0, total: 0, dur: 0, tools: 0, reported: 0 };
  (results || []).forEach((r) => {
    const u = r.usage || {};
    t.input += u.input_tokens || 0;
    t.output += u.output_tokens || 0;
    t.total += u.total_tokens || 0;
    t.dur += r.duration_ms || 0;
    t.tools += u.tool_calls || 0;
    if (u.reported) t.reported += 1;
  });
  return t;
}

function benchUsageBlock(results) {
  if (!results || !results.length) return '';
  const t = benchUsageTotals(results);
  const n = results.length;
  const total = t.reported ? t.total.toLocaleString('en-US') : '接口未返回用量';
  return `
    <div class="bench-usage">
      <div><span>总 tokens</span><b>${total}</b></div>
      <div><span>输入 / 输出</span><b>${t.input.toLocaleString('en-US')} / ${t.output.toLocaleString('en-US')}</b></div>
      <div><span>平均 tokens / 用例</span><b>${Math.round(t.total / n).toLocaleString('en-US')}</b></div>
      <div><span>平均耗时 / 用例</span><b>${(t.dur / n / 1000).toFixed(1)}s</b></div>
      <div><span>工具调用</span><b>${t.tools}</b></div>
    </div>`;
}

// Side-by-side comparison of several runs (one per model).
function benchCompareHtml(cmp) {
  const runs = cmp.runs || [];
  const metrics = [
    ['模型', (r) => esc(r.model)],
    ['版本变体', (r) => `<span class="bench-tag">${esc(r.variant_label || '当前版本')}</span>`],
    ['状态', (r) => benchStatusText(r.status)],
    ['通过率', (r) => (r.done > 0 ? `<b class="b-rate">${(r.pass_rate * 100).toFixed(1)}%</b>` : '—')],
    ['通过 / 未通过 / 待人工', (r) => `${r.passed} / ${r.failed} / ${r.pending}`],
    ['技能版本', (r) => esc(capVersionText(r.skills))],
    ['MCP 版本', (r) => esc(capVersionText(r.mcp_servers))],
    ['总 tokens', (r) => (r.total_tokens ? r.total_tokens.toLocaleString('en-US') : '—')],
    ['平均 tokens / 用例', (r) => (r.avg_tokens ? r.avg_tokens.toLocaleString('en-US') : '—')],
    ['平均耗时 / 用例', (r) => `${(r.avg_duration_ms / 1000).toFixed(1)}s`],
    ['工具调用', (r) => String(r.tool_calls)],
  ];
  const mark = (p) => (p === 1 ? '<span class="b-ok">✓</span>' : p === 0 ? '<span class="b-fail">✗</span>' : '<span class="b-pend">?</span>');
  const cellOf = (col, name) => {
    const c = (col.cells || []).find((x) => x.case === name);
    return c ? mark(c.passed) : '<span class="bench-meta">—</span>';
  };
  const head = `<tr><th>指标</th>${runs.map((r) => `<th>${esc(r.name)}</th>`).join('')}</tr>`;
  const metricRows = metrics.map(([label, fn]) => `<tr><td>${label}</td>${runs.map((r) => `<td>${fn(r)}</td>`).join('')}</tr>`).join('');
  const caseRows = (cmp.case_names || []).map((name) => `<tr><td>${esc(name)}</td>${cmp.matrix.map((col) => `<td>${cellOf(col, name)}</td>`).join('')}</tr>`).join('');

  // "配置差异": what each run changed relative to the first selected run.
  const diffs = (cmp.diffs || []).map((d) => `
    <div class="bench-diff">
      <b>${esc(d.name)}</b>
      <span class="bench-meta"> 相比「${esc(runs[0] ? runs[0].name : '')}」</span>
      ${(d.changes || []).length
        ? `<table class="bench-cmp bench-diff-table"><thead><tr><th>配置项</th><th>基准</th><th>本运行</th></tr></thead>
            <tbody>${d.changes.map((c) => `<tr><td>${esc(c.label)}</td><td>${esc(c.from)}</td><td><b>${esc(c.to)}</b></td></tr>`).join('')}</tbody></table>`
        : '<div class="bench-meta">配置完全相同</div>'}
    </div>`).join('');

  return `
    <div class="bench-cmp-wrap">
      <div class="bench-sub">配置差异（判断差异是否只来自一个变量）</div>
      ${diffs || '<div class="bench-meta">只选了一条运行，没有可对比的差异。</div>'}
      <div class="bench-sub">指标对比</div>
      <table class="bench-cmp"><thead>${head}</thead><tbody>${metricRows}</tbody></table>
      <div class="bench-sub">逐用例结果</div>
      <table class="bench-cmp"><thead><tr><th>用例</th>${runs.map((r) => `<th>${esc(r.variant_label || r.model)}</th>`).join('')}</tr></thead>
        <tbody>${caseRows || '<tr><td colspan="99" class="bench-meta">暂无用例结果</td></tr>'}</tbody></table>
    </div>`;
}

// `git v2、fs` from the versioned snapshot; legacy runs have no detail.
function capVersionText(items) {
  if (!Array.isArray(items)) return '—';
  if (!items.length) return '（无）';
  return items.map((it) => (it.version > 0 ? `${it.name} v${it.version}` : it.name)).join('、');
}

function renderBenchDetail() {
  const box = $('#bench-detail');
  if (!box || !S.bench.detail) return;
  const d = S.bench.detail;
  if (d.kind === 'compare') {
    box.innerHTML = `
      <div class="bench-sub">多运行对比 · ${(S.bench.cmp.runs || []).length} 条运行
        <button class="bench-btn" data-act="compare">导出 xlsx</button>
        <button class="bench-btn" data-act="close-detail">收起</button>
      </div>
      ${benchCompareHtml(S.bench.cmp)}`;
  } else if (d.kind === 'dataset') {
    const rows = d.cases.map((c) => `
      <div class="bench-case">
        <div class="bench-case-head"><b>${esc(c.name)}</b>
          <span class="bench-meta">${benchJudgeText(c.judge)} · ${c.expected ? esc(c.expected).slice(0, 60) : '无期望'}</span></div>
        <div class="bench-case-body">${esc(c.prompt)}</div>
      </div>`).join('');
    box.innerHTML = `
      <div class="bench-sub">数据集「${esc(d.dataset.name)}」用例 · ${d.cases.length}
        <button class="bench-btn" data-act="close-detail">收起</button></div>
      ${rows || '<div class="pane-empty small">（空）</div>'}`;
  } else {
    const run = d.run;
    const rows = d.results.map((r) => `
      <div class="bench-result">
        <div class="bench-result-head">
          <b>${esc(r.case_name)}</b>
          <span class="bench-badge ${benchPassedClass(r.passed)}">${benchPassedText(r.passed)}</span>
          <span class="bench-meta">${benchJudgeText(r.judge)} · ${r.duration_ms}ms · ${(r.usage && r.usage.reported) ? (r.usage.total_tokens + ' tokens') : '无用量'} · 会话 ${esc(r.session_id.slice(0, 12))}</span>
        </div>
        <div class="bench-detail-line">${esc(r.detail || '')}${r.manual_note ? `（人工：${esc(r.manual_note)}）` : ''}</div>
        <div class="bench-answer">${esc((r.answer || '').slice(0, 800))}</div>
        ${(r.passed === null || r.passed === undefined) ? `
          <div class="bench-manual">
            <button class="bench-btn" data-act="manual" data-id="${esc(r.id)}" data-pass="1">判为通过</button>
            <button class="bench-btn danger" data-act="manual" data-id="${esc(r.id)}" data-pass="0">判为未通过</button>
          </div>` : ''}
      </div>`).join('');
    box.innerHTML = `
      <div class="bench-sub">运行「${esc(run.name)}」
        <button class="bench-btn" data-act="close-detail">收起</button>
        ${run.status === 'running' ? '<span class="bench-meta">执行中，每 3 秒自动刷新…</span>' : ''}
      </div>
      ${benchRunSummary(run)}
      ${benchUsageBlock(d.results)}
      ${rows || '<div class="pane-empty small">暂无结果</div>'}`;
  }
  box.querySelectorAll('[data-act="manual"]').forEach((btn) => {
    btn.onclick = async () => {
      try {
        await api(`/api/bench/results/${encodeURIComponent(btn.dataset.id)}`, {
          method: 'PATCH',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ passed: btn.dataset.pass === '1' }),
        });
        await openBenchRun(S.bench.detail.run.id);
        await loadBench();
      } catch (err) { alert(`保存失败：${err.message}`); }
    };
  });
  box.querySelectorAll('[data-act="close-detail"]').forEach((btn) => {
    btn.onclick = () => { S.bench.detail = null; renderBench(); };
  });
}

function benchJudgeText(j) {
  return j === 'contains' ? '包含' : j === 'regex' ? '正则' : j === 'exact' ? '精确' : '人工';
}

async function benchCompareExport() {
  const ids = [...S.bench.compare];
  if (ids.length < 2) { alert('请至少勾选两个运行'); return; }
  try {
    const res = await fetch('/api/bench/compare', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ run_ids: ids }),
    });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const blob = await res.blob();
    const a = document.createElement('a');
    a.href = URL.createObjectURL(blob);
    a.download = '评测对比.xlsx';
    a.click();
    URL.revokeObjectURL(a.href);
  } catch (err) {
    alert(`对比导出失败：${err.message}`);
  }
}
