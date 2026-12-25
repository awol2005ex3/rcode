'use strict';

/* panels/files — workspace file tree (lazy per-directory expansion), file
   preview with line-selection → composer reference, and file management:
   download, delete, mkdir, chunked upload and drag-and-drop upload. */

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
        <input id="file-search-input" class="small" placeholder="搜索文件名…" style="display:none" />
        <button id="btn-upload-file" class="btn ghost small" title="上传文件到目标目录（大文件自动分片）">⬆ 上传</button>
        <button id="btn-new-dir" class="btn ghost small" title="在目标目录下新建文件夹">＋ 文件夹</button>
        <button id="btn-refresh-tree" class="btn ghost small" title="刷新文件树">⟳</button>
        <button id="btn-search" class="btn ghost small" title="搜索文件（回车执行）">🔍</button>
      </div>
      <div class="upload-target" id="upload-target"></div>
      <div id="upload-progress" class="upload-progress hidden"></div>
      <div class="drop-hint">释放以上传到工作区</div>
      <div id="pane-tree"></div>
      <div id="search-results"></div>
      <div class="file-preview" id="file-preview"><div class="fp-path">点击任意文件预览内容</div></div>`;
    const up = $('#btn-upload-file');
    if (up) up.onclick = () => $('#file-upload-input').click();
    const nd = $('#btn-new-dir');
    if (nd) nd.onclick = promptNewDir;
    const rt = $('#btn-refresh-tree');
    if (rt) rt.onclick = loadTree;
    const sb = $('#btn-search');
    if (sb) sb.onclick = toggleFileSearch;
    bindFileSearch();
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

/// Wrap every occurrence of `term` in `text` with a <mark> highlight. The input
/// is already HTML-escaped by the caller; the term is regex-escaped so it can't
/// inject markup. Returns the text unchanged when term is empty.
function highlightTerm(text, term) {
  if (!term) return text;
  let safe;
  try { safe = term.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'); }
  catch { return text; }
  const re = new RegExp(safe, 'gi');
  return String(text).replace(re, '<mark>$&</mark>');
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
      const term = S.fileSearchTerm;
      // Render as a line-numbered grid so the selection toolbar can compute
      // which line range the user selected (row index = DOM position). When a
      // workspace search is active, the matched term is highlighted inline.
      const body = lines.map((l, i) =>
        `<div class="fp-line" data-ln="${i + 1}"><span class="fp-ln">${i + 1}</span><span class="fp-tx">${highlightTerm(esc(l), term) || ' '}</span></div>`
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

// ── workspace search (by name or content) ─────────────────────────────────
// A small input in the files pane searches the whole workspace. `name` mode
// matches file names; `content` also greps readable text files. Hits are
// rendered as rows that open the same preview as clicking a tree file.

let fileSearchMode = 'name';

function bindFileSearch() {
  const input = $('#file-search-input');
  if (!input) return;
  input.onkeydown = (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      const q = input.value.trim();
      if (q) runWorkspaceSearch(q);
    } else if (e.key === 'Escape') {
      exitFileSearch();
    }
  };
}

function exitFileSearch() {
  const input = $('#file-search-input');
  if (!input) return;
  input.value = '';
  input.style.display = 'none';
  S.fileSearchTerm = '';
  const tree = $('#pane-tree');
  if (tree) tree.style.display = '';
  const sr = $('#search-results');
  if (sr) sr.innerHTML = '';
}

async function runWorkspaceSearch(q) {
  const sr = $('#search-results');
  if (!sr) return;
  const tree = $('#pane-tree');
  if (tree) tree.style.display = 'none'; // hide the file tree while showing hits
  S.fileSearchTerm = q;
  sr.innerHTML = '<div class="tree-hint">搜索中…</div>';
  try {
    const data = await api(`/api/workspace/search?q=${encodeURIComponent(q)}&mode=${encodeURIComponent(fileSearchMode)}`);
    const items = Array.isArray(data.items) ? data.items : [];
    if (!items.length) {
      sr.innerHTML = '<div class="tree-hint">没有匹配的文件</div>';
      return;
    }
    sr.innerHTML = `<div class="pane-title">搜索「${esc(q)}」 · ${items.length} 个结果</div>` +
      items.map((it) => `
        <div class="tree-row" data-path="${esc(it.path)}" data-dir="" data-name="${esc(it.name)}">
          <span class="t-glyph">&#183;</span><span class="t-name">${esc(it.path)}</span>
          <span class="t-act" title="${it.match === 'name' ? '文件名匹配' : '内容匹配'}">${it.match === 'name' ? '名' : '文'}</span>
        </div>`).join('');
    sr.querySelectorAll('.tree-row').forEach((row) => {
      row.onclick = () => openFile(row.dataset.path, row);
    });
  } catch (err) {
    sr.innerHTML = `<div class="tree-hint">搜索失败：${esc(err.message)}</div>`;
  }
}

// Toggle the search input on the files pane. Enter runs the search, Escape
// exits; the 🔍 button toggles it. Each open cycles the mode name → content.
function toggleFileSearch() {
  const input = $('#file-search-input');
  if (!input) return;
  if (input.style.display === 'none') {
    input.style.display = '';
    input.focus();
    // Cycle the mode on each open: name → content → name.
    fileSearchMode = fileSearchMode === 'name' ? 'content' : 'name';
    input.placeholder = fileSearchMode === 'content' ? '搜索文件内容…' : '搜索文件名…';
  } else {
    exitFileSearch();
  }
}
