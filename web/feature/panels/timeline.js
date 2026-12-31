'use strict';

/* panels/timeline — the tool timeline pane: one row per trace entry, plus
   the in-place patch used while a row is still streaming. */

/// Short single-line preview for a trace entry, mirroring dsh's one-line ledger.
function traceSub(item) {
  switch (item.kind) {
    case 'user': return (item.text || '').replace(/\s+/g, ' ').slice(0, 120);
    case 'assistant': return (item.text || '').replace(/\s+/g, ' ').slice(0, 120) || '（生成中…）';
    case 'thinking': return (item.text || '').replace(/\s+/g, ' ').slice(0, 120) || '（思考中…）';
    case 'tool': {
      const why = toolReason(item.args);
      const summary = argSummary(item.name, item.args);
      return why ? `${summary}${summary ? ' · ' : ''}${why}`.slice(0, 120) : summary;
    }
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
    const why = toolReason(item.args);
    content = (why ? `<div class="tl-label">调用原因</div><pre>${esc(why)}</pre>` : '') +
      `<div class="tl-label">参数</div><pre>${esc(JSON.stringify(item.args ?? {}, null, 2))}</pre>` +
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
    ${item.model ? `<span>模型 ${esc(item.model)}</span>` : ''}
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
  const idx = entry.order - 1;
  const row = pane.querySelector(`.tl-item[data-i="${idx}"]`);
  if (!row) return;
  const meta = TRACE_KIND[entry.kind] || TRACE_KIND.context;
  const sub = row.querySelector('.tl-sub');
  if (sub) sub.textContent = traceSub(entry);
  const kind = row.querySelector('.tl-kind');
  // `label` lets one kind carry several sub-labels (the ACP lane: 接管 /
  // 任务 / 助手 / 思考 / 计划 / 结论), so a row says what it actually is.
  if (kind) kind.textContent = entry.label || meta.label;
  const name = row.querySelector('.tl-name');
  if (name) name.textContent = entry.name || '';
  const model = row.querySelector('.tl-model');
  if (model) model.textContent = entry.model || '';
  const dur = entry.duration > 0 ? fmtMs(entry.duration) : '';
  const ms = row.querySelector('.tl-ms');
  if (dur) {
    if (ms) ms.textContent = dur;
    else if (row.querySelector('.tl-line')) {
      const el = document.createElement('span');
      el.className = 'tl-ms';
      el.textContent = dur;
      row.querySelector('.tl-line').appendChild(el);
    }
  } else if (ms) ms.remove();
  const state = entry.kind === 'tool' ? (entry.state || 'run') : (entry.endedAt ? 'done' : 'live');
  const stateGlyph = entry.kind === 'tool'
    ? ({ run: '◌', ok: '✓', err: '✕', wait: '⏸' }[state] || '◌')
    : (state === 'live' ? '●' : '');
  const st = row.querySelector('.tl-state');
  if (st) { st.className = `tl-state ${state}`; st.textContent = stateGlyph; }
  const detail = row.querySelector('.tl-body-detail');
  if (detail) detail.innerHTML = traceDetailInner(entry);
  const seg = pane.querySelector(`.tl-seg[data-i="${idx}"]`);
  if (seg) {
    const err = entry.kind === 'tool' && state === 'err';
    const busy = entry.kind === 'tool' && (state === 'wait' || state === 'run');
    seg.className = `tl-seg k-${meta.cls}${err ? ' err' : busy ? ' run' : ''}`;
  }
}

function traceGlyph(item) {
  switch (item.kind) {
    case 'user': return '&#9671;';
    case 'assistant': return '&#9679;';
    case 'thinking': return '&#9678;';
    case 'tool': return esc(glyph(item.name));
    case 'acp': return '&#9670;';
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
            <span class="tl-kind">${esc(item.label || meta.label)}</span>
            ${item.kind === 'tool' ? `<span class="tl-name">${esc(item.name || '')}</span>` : ''}
            ${item.model ? `<span class="tl-model">${esc(item.model)}</span>` : ''}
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
