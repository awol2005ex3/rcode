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

/// The expandable body: start/end wall-clock, duration, then the full content
/// (full text for user / assistant / thinking / context, args + output for tools).
function traceDetail(item) {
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
  return `<div class="tl-body-detail">
    <div class="tl-meta">
      ${t.start ? `<span>开始 ${t.start}</span>` : ''}
      ${t.end ? `<span>结束 ${t.end}</span>` : ''}
      ${t.dur ? `<span>${t.dur}</span>` : ''}
    </div>${content}</div>`;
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
  const trace = S.trace;
  $('#badge-tools').textContent = S.tools.length;
  if (!trace.length) {
    pane.innerHTML = '<div class="pane-empty">还没有轨迹<br>发送一条任务后，这里会按序记录每一步</div>';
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

  // Full re-render, restoring which rows the user had expanded. During streaming
  // only the expanded row's detail changes, so this stays cheap and keeps the
  // open state stable instead of collapsing it on every delta.
  const openIdx = new Set(
    Array.from(pane.querySelectorAll('.tl-item.open')).map((el) => el.dataset.i));
  pane.innerHTML = `<div class="tl-head">${strip}${legend}</div>` +
    `<div class="pane-title">本轮轨迹 · ${trace.length} 步 · 点击行查看时间与内容</div>` +
    trace.map((item) => traceRow(item, openIdx.has(String(item.order - 1)))).join('');
  bindTimeline(pane);
  followTimeline(pane);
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

function renderChanges() {
  $('#badge-diffs').textContent = S.diffs.length;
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
  const side = $('#side-tree');
  const pane = $('#pane-tree');
  if (side) side.innerHTML = html;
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
    const pane = $('#pane-files');
    if (pane) pane.innerHTML = `<div class="pane-title">${esc(S.treeRoot)}</div>
      <div class="file-tools">
        <button id="btn-upload-file" class="btn ghost small" title="上传文件到目标目录（大文件自动分片）">⬆ 上传</button>
        <button id="btn-new-dir" class="btn ghost small" title="在目标目录下新建文件夹">＋ 文件夹</button>
        <button id="btn-refresh-tree" class="btn ghost small" title="刷新文件树">⟳</button>
      </div>
      <div class="upload-target" id="upload-target"></div>
      <div id="upload-progress" class="upload-progress hidden"></div>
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
    const side = $('#side-tree');
    const pane = $('#pane-tree');
    if (side) side.innerHTML = msg;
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

async function openFile(path, row) {
  try {
    const data = await api(`/api/workspace/file?path=${encodeURIComponent(path)}`);
    S.selectedFile = path;
    $$('.tree-row').forEach((el) => el.classList.toggle('selected', el.dataset.path === path));
    const preview = $('#file-preview');
    if (preview) {
      const lines = String(data.content).split('\n');
      // Render as a line-numbered grid so the selection toolbar can compute
      // which line range the user selected (row index = DOM position).
      const body = lines.map((l, i) =>
        `<div class="fp-line" data-ln="${i + 1}"><span class="fp-ln">${i + 1}</span><span class="fp-tx">${esc(l) || ' '}</span></div>`
      ).join('');
      preview.innerHTML = `<div class="fp-path">${esc(data.path)} · ${data.size} B</div><div class="fp-code">${body}</div>`;
      // Store a workspace-relative path for the @reference.
      const root = String(S.treeRoot || '').replace(/\\/g, '/').replace(/\/+$/, '');
      const abs = String(data.path || '').replace(/\\/g, '/').replace(/\/+$/, '');
      if (root && abs.toLowerCase().startsWith(root.toLowerCase() + '/')) {
        S.currentPreviewRef = abs.slice(root.length + 1);
      } else {
        S.currentPreviewRef = abs || null;
      }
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

function mcpServerCard(s) {
  const open = S.mcpExpanded.has(s.name);
  const cache = S.mcpTools.get(s.name);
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
        <span class="cap-tag">${esc(s.transport)} · ${esc(s.source)}</span>
        ${s.disabled ? '<span class="cap-off">已禁用</span>' : ''}
      </div>
      <div class="cap-desc">${esc(s.status || '待首次提问连接')}${s.error ? ` · ${esc(s.error)}` : ''}</div>
      ${open ? `<div class="mcp-tools">${body}</div>` : ''}
    </div>`;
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
  if (badge) badge.textContent = skills.length + servers.filter((s) => !s.disabled).length;

  const roots = (d.roots || []).map((r) => `
    <div class="cap-root">
      <span class="cap-tag">${esc(r.kind)}</span>
      <code>${esc(r.path)}</code>
      <span class="cap-flags">skills ${r.skills ? '✓' : '—'} · mcp.json ${r.mcp ? '✓' : '—'}</span>
    </div>`).join('');
  const skillCards = skills.length ? skills.map((s) => `
    <div class="cap-card">
      <div class="cap-head"><strong>${esc(s.name)}</strong><span class="cap-tag">${esc(s.source)}</span></div>
      <div class="cap-desc">${esc(s.description || '')}</div>
      <code>${esc(s.path)}</code>
    </div>`).join('') : '<div class="pane-empty">未发现技能（skills/&lt;name&gt;/SKILL.md）</div>';
  const serverCards = servers.length ? servers.map(mcpServerCard).join('')
    : '<div class="pane-empty">未配置 MCP server</div>';
  const errorBlock = errors.length
    ? `<div class="cap-errors">${errors.map((e) => `<div>· ${esc(e)}</div>`).join('')}</div>` : '';

  const agentsMdLine = d.agents_md_bytes > 0
    ? `<div class="cap-root"><span class="cap-tag">project</span><code>AGENTS.md</code><span class="cap-flags">已注入系统提示词 · ${(d.agents_md_bytes / 1024).toFixed(1)} KiB</span></div>`
    : `<div class="cap-root"><span class="cap-tag">project</span><code>AGENTS.md</code><span class="cap-flags">未找到（工作区根目录无此文件）</span></div>`;

  pane.innerHTML = `
    <div class="cap-bar">
      <div class="pane-title">能力来源 · ${esc(d.workspace || '')}</div>
      <button id="btn-reload-agents" class="btn ghost small">⟳ 重新加载</button>
    </div>
    <div class="cap-roots">${roots}</div>
    ${agentsMdLine}
    ${errorBlock}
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
    S.mcpTools.set(name, { state: 'ok', tools: data.tools || [] });
  } catch (err) {
    S.mcpTools.set(name, { state: 'error', error: err.message });
  }
  renderCapabilities();
}

async function loadCapabilities() {
  try {
    S.capabilities = await api('/api/agents');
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

function switchTab(tab) {
  S.tab = tab;
  $$('.tab').forEach((b) => b.classList.toggle('active', b.dataset.tab === tab));
  $$('.pane').forEach((p) => p.classList.toggle('active', p.id === `pane-${tab}`));
  if (tab === 'agents') loadCapabilities();
  if (tab === 'context') loadContextStats();
}

// ── context statistics (dsh-context port) ────────────────────────────────────
// The server computes real provider-reported token usage plus an estimated
// remainder for messages that carry no usage, then returns the current window
// pressure and compaction history. We cache the last payload so switching back
// to the tab is instant.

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

function fmtNum(n) {
  return (n ?? 0).toLocaleString('en-US');
}

function contextBar(pct) {
  const safe = Math.max(0, Math.min(100, pct));
  return `<div class="ctx-bar" title="${safe.toFixed(1)}% 已占用"><div class="ctx-bar-fill" style="width:${safe}%;"></div></div>`;
}

// ── inline-SVG charts (zero dependencies, matches the project's no-build rule)
const CTX_PALETTE = ['#7aa2ff', '#a78bfa', '#48d597', '#e3b341', '#ff6b6b', '#5fd4e8', '#f28fb2', '#9aa7ff'];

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

/// Vertical bar chart of per-request context size. `points` = [{ total, cache_read, ... }].
function contextTrendChart(points) {
  if (!points.length) return '<div class="ctx-foot">还没有逐请求用量数据。</div>';
  const W = 520, H = 130, padL = 6, padB = 16, padT = 6;
  const innerH = H - padB - padT;
  const max = Math.max(...points.map((p) => p.total || 0), 1);
  const n = points.length;
  // Bars share width; a gap keeps them readable up to ~60 points then thin out.
  const gap = n > 40 ? 1 : 2;
  const bw = Math.max(2, (W - padL * 2 - gap * (n - 1)) / n);
  const bars = points.map((p, i) => {
    const h = Math.max(1, ((p.total || 0) / max) * innerH);
    const x = padL + i * (bw + gap);
    const y = padT + innerH - h;
    const cacheH = Math.max(0, Math.min(h, ((p.cache_read || 0) / max) * innerH));
    const cachedSeg = cacheH > 0
      ? `<rect x="${x.toFixed(1)}" y="${(y + h - cacheH).toFixed(1)}" width="${bw.toFixed(1)}" height="${cacheH.toFixed(1)}" fill="var(--green)" opacity="0.55"><title>#${i + 1} 缓存命中 ${fmtNum(p.cache_read)}</title></rect>`
      : '';
    return `<rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${bw.toFixed(1)}" height="${h.toFixed(1)}" fill="var(--accent)" opacity="0.9"><title>#${i + 1} · 总 ${fmtNum(p.total)} · 入 ${fmtNum(p.input)} · 出 ${fmtNum(p.output)}</title></rect>${cachedSeg}`;
  }).join('');
  return `
    <div class="ctx-trend">
      <svg viewBox="0 0 ${W} ${H}" width="100%" height="${H}" preserveAspectRatio="none">
        <line x1="0" y1="${padT + innerH}" x2="${W}" y2="${padT + innerH}" stroke="var(--border)"/>
        ${bars}
      </svg>
      <div class="ctx-trend-axis">
        <span>峰值 ${compactNum(max)}</span>
        <span>${n} 轮请求 · 每柱为一次模型响应</span>
      </div>
    </div>`;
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
  const estTokens = stats.estimated_context_tokens ?? 0;
  const window = stats.window ?? 0;
  const threshold = stats.threshold_tokens ?? 0;
  const remain = Math.max(0, window - estTokens);
  const compactOn = !!stats.compaction_enabled;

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
      ${contextBar(pct)}
      <div class="ctx-row"><span>触发压缩阈值</span><code>${fmtNum(threshold)} tokens (80%)</code></div>
      <div class="ctx-row"><span>剩余可用</span><code>${fmtNum(remain)} tokens</code></div>
      <div class="ctx-foot">这是压缩后<strong>实际发送给模型</strong>的窗口大小——触发压缩会下降。下方「累计消耗」是历史累计，只增不减。</div>
    </div>`;

  // ── 2. token composition donut ────────────────────────────────────────
  const comp = stats.composition || {};
  const donutSlices = [
    { label: '用户消息', value: comp.user || 0, color: CTX_PALETTE[0] },
    { label: '助手回答', value: comp.assistant || 0, color: CTX_PALETTE[1] },
    { label: '推理思考', value: comp.reasoning || 0, color: CTX_PALETTE[2] },
    { label: '工具结果', value: comp.tool_results || 0, color: CTX_PALETTE[3] },
  ];
  const compHtml = `
    <div class="ctx-card">
      <div class="ctx-card-head"><strong>Token 组成</strong><span class="ctx-badge dim">按来源估算</span></div>
      ${contextDonut(donutSlices) || '<div class="ctx-foot">暂无消息可统计。</div>'}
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
      <div class="ctx-card-head"><strong>逐请求上下文趋势</strong><span class="ctx-badge dim">绿=缓存命中</span></div>
      ${contextTrendChart(trend)}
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
    ${usageHtml}
    ${toolHtml}
    ${msgHtml}
    ${compHtmlHist}`;
  const btn = $('#btn-reload-context');
  if (btn) btn.onclick = loadContextStats;
}
