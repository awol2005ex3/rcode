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
    if (preview) preview.innerHTML = `<div class="fp-path">${esc(data.path)} · ${data.size} B</div><pre>${esc(data.content)}</pre>`;
    if (row && !$('#pane-files').contains(row)) switchTab('files');
  } catch (err) {
    const preview = $('#file-preview');
    if (preview) preview.innerHTML = `<div class="fp-path">读取失败：${esc(err.message)}</div>`;
  }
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

  pane.innerHTML = `
    <div class="cap-bar">
      <div class="pane-title">能力来源 · ${esc(d.workspace || '')}</div>
      <button id="btn-reload-agents" class="btn ghost small">⟳ 重新加载</button>
    </div>
    <div class="cap-roots">${roots}</div>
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
}
