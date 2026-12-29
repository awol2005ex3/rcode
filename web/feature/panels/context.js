'use strict';

/* panels/context — context-window statistics: provider-reported token usage,
   window pressure, compaction history, per-request trend and category browser. */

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

// Fetch once and cache the payload in S.contextStats; the trend-mode switch
// re-renders from that cache instead of paying for another round-trip.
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
  const pushBtn = scope === 'workspace'
    ? `<button class="mem-push" title="推送到全局记忆" data-id="${esc(m.id)}">↑ 推送全局</button>`
    : '';
  return `
    <div class="mem-card" data-id="${esc(m.id)}" data-scope="${scope}">
      <div class="mem-head">
        ${memoryBadge(m.kind)}
        <span class="mem-title">${esc(m.title || '')}</span>
        ${pushBtn}
        <button class="mem-del" title="删除这条记忆" data-id="${esc(m.id)}" data-scope="${scope}">✕</button>
      </div>
      <div class="mem-content">${esc(m.content || '')}</div>
      <div class="mem-meta">${kw}${exp}</div>
    </div>`;
}

// Two sections on purpose: workspace memories only apply here, global ones
// travel with the user. Expired rows are filtered server-side, so a missing
// entry means "gone", not "hidden".
function renderMemory(data) {
  const pane = $('#pane-memory');
  if (!pane) return;
  const ws = data.workspace || [];
  const gl = data.global || [];
  const total = ws.length + gl.length;
  const badge = $('#badge-memory');
  if (badge) badge.textContent = total;
  const toolbar = `
    <div class="ctx-toolbar">
      <div class="pane-title">记忆</div>
      <button id="btn-reload-memory" class="btn ghost small">⟳ 刷新</button>
    </div>`;
  if (!total) {
    pane.innerHTML = toolbar
      + '<div class="pane-empty">还没有记忆<br>任务完成后 agent 会把可复用的经验/坑存到这里；过期的不会显示</div>';
    const btn = $('#btn-reload-memory');
    if (btn) btn.onclick = loadMemory;
    return;
  }
  const section = (title, list, scope) => `
    <div class="pane-title">${title} · ${list.length}</div>
    ${list.length ? list.map((m) => memoryCard(m, scope)).join('') : '<div class="pane-empty small">（空）</div>'}`;
  pane.innerHTML = toolbar
    + section('本工作区记忆', ws, 'workspace')
    + section('全局记忆', gl, 'global');
  const reloadBtn = $('#btn-reload-memory');
  if (reloadBtn) reloadBtn.onclick = loadMemory;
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
  // Promote a workspace memory into the global store.
  pane.querySelectorAll('.mem-push').forEach((btn) => {
    btn.onclick = async () => {
      btn.disabled = true;
      try {
        const res = await api('/api/memory/promote', {
          method: 'POST',
          body: JSON.stringify({ id: btn.dataset.id, session: S.currentId || '' }),
        });
        await loadMemory();
        if (!res.created) alert('全局记忆中已有相同内容，无需重复推送。');
      } catch (err) {
        alert(`推送失败：${err.message}`);
        btn.disabled = false;
      }
    };
  });
}

// Exact thousand separators for figures the user may want to compare; the
// charts use compactNum instead to keep labels short.
function fmtNum(n) {
  return (n ?? 0).toLocaleString('en-US');
}

// Pressure bar with the compaction threshold drawn as a marker. The marker sits
// at threshold/window so the bar stays valid even if the threshold changes.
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

// Chart-friendly abbreviation (1.2k / 3.4M). Rounds to one decimal on purpose:
// these numbers are estimates, not accounting.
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

// Build every card of the pane from one payload and return nothing: the whole
// body is one innerHTML assignment, which keeps the eleven cards consistent with
// each other (they all read the same stats snapshot).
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
  // Tiered mode keeps the raw transcript and renders fold blocks over it:
  // show what unloading and folding hold back so the window figure is readable.
  const tiered = stats.tiered || {};
  const blocks = tiered.blocks || {};
  const tieredHtml = tiered.mode === 'tiered'
    ? `<div class="ctx-card">
        <div class="ctx-card-head"><strong>分层折叠</strong><span class="ctx-badge dim">tiered</span></div>
        <div class="ctx-row"><span>原始 transcript</span><code>${fmtNum(tiered.raw_transcript_tokens ?? 0)} tokens</code></div>
        <div class="ctx-row"><span>已卸载工具结果</span><code>${tiered.unloaded_results ?? 0} 个 · ${fmtNum(tiered.unloaded_tokens ?? 0)} tokens（可 context_retrieve 取回）</code></div>
        <div class="ctx-row"><span>折叠块</span><code>T1 ${blocks.tier1 ?? 0} · T2 ${blocks.tier2 ?? 0} · T3 ${blocks.tier3 ?? 0}</code></div>
      </div>`
    : '';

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

  // ── 4c. tool execution outcomes: success rate, per-tool split, top failures
  const te = stats.tool_exec || {};
  const teTotal = te.total ?? 0;
  const teOk = te.ok ?? Math.max(0, teTotal - (te.failed ?? 0));
  const teFailed = te.failed ?? 0;
  const tePct = te.success_pct ?? 0;
  const teByTool = (te.by_tool || []).slice(0, 8);
  const teReasons = te.top_failures || [];
  const toolExecHtml = `
    <div class="ctx-card">
      <div class="ctx-card-head">
        <strong>工具执行</strong>
        <span class="ctx-badge ${teFailed ? 'off' : 'ok'}">成功率 ${tePct.toFixed(1)}%</span>
      </div>
      ${teTotal ? `
        <div class="ctx-grid ctx-grid-3">
          <div class="ctx-metric"><div class="ctx-metric-val">${fmtNum(teTotal)}</div><div class="ctx-metric-lab">总调用</div></div>
          <div class="ctx-metric"><div class="ctx-metric-val" style="color:var(--green)">${fmtNum(teOk)}</div><div class="ctx-metric-lab">成功</div></div>
          <div class="ctx-metric"><div class="ctx-metric-val" style="color:var(--red)">${fmtNum(teFailed)}</div><div class="ctx-metric-lab">失败</div></div>
        </div>
        ${teByTool.map((r) => `
          <div class="ctx-row">
            <span>${esc(r.name)} · ${fmtNum(r.total)} 次</span>
            <code><span style="color:var(--green)">${fmtNum(r.ok)}</span> / <span style="color:var(--red)">${fmtNum(r.failed)}</span></code>
          </div>`).join('')}
        <div class="ctx-foot">按工具拆分（成功 / 失败），取调用次数最多的 ${teByTool.length} 个。</div>
        ${teFailed
    ? `<div class="ctx-foot">失败原因 Top ${teReasons.length}</div>
           ${teReasons.map((r) => `
             <div class="ctx-row">
               <span title="${esc(r.sample || '')}">${esc(r.reason)}</span>
               <code style="color:var(--red)">${fmtNum(r.count)} 次</code>
             </div>`).join('')}
           <div class="ctx-foot">悬停可看一条原始失败信息；原因按工具返回文案归类，不是精确判定。</div>`
    : '<div class="ctx-foot">没有失败的工具调用。</div>'}
      ` : '<div class="ctx-foot">本会话还没有工具调用。</div>'}
    </div>`;

  // ── 4d. context browser (drill-down by source) ────────────────────────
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

  // ── 6b. ACP takeover activity (external agent) ───────────────────────
  const acp = stats.acp || {};
  const acpHtml = (acp.takeovers || acp.tools || acp.messages)
    ? `<div class="ctx-card">
        <div class="ctx-card-head"><strong>ACP 接管统计</strong><span class="ctx-badge dim">外部 agent</span></div>
        <div class="ctx-grid">
          <div class="ctx-metric"><div class="ctx-metric-val">${acp.takeovers ?? 0}</div><div class="ctx-metric-lab">接管次数</div></div>
          <div class="ctx-metric"><div class="ctx-metric-val">${acp.tools ?? 0}</div><div class="ctx-metric-lab">工具调用</div></div>
          <div class="ctx-metric"><div class="ctx-metric-val">${acp.messages ?? 0}</div><div class="ctx-metric-lab">正文块</div></div>
          <div class="ctx-metric"><div class="ctx-metric-val">${acp.thoughts ?? 0}</div><div class="ctx-metric-lab">思考块</div></div>
        </div>
        <div class="ctx-row"><span>外部报告用量</span><code>${fmtNum(acp.used_tokens ?? 0)} tokens${acp.context_size ? ` / ${fmtNum(acp.context_size)}` : ''}</code></div>
        ${acp.cost ? `<div class="ctx-row"><span>外部报告费用</span><code>$${Number(acp.cost).toFixed(4)}</code></div>` : ''}
        ${(acp.by_tool || []).length ? `<div class="ctx-foot">工具排行：${acp.by_tool.map((t) => `${esc(t.name)} ×${t.count}`).join(' · ')}</div>` : ''}
        <div class="ctx-foot">来自外部 ACP agent 的事件与 usage_update，与内置 agent 的 token 累计分开统计。</div>
      </div>`
    : '';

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
    ${tieredHtml}
    ${compHtml}
    ${trendHtml}
    ${timingHtml}
    ${toolExecHtml}
    ${browserHtml}
    ${usageHtml}
    ${toolHtml}
    ${msgHtml}
    ${acpHtml}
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
