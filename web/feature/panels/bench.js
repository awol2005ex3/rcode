'use strict';

/* panels/bench — benchmark pane: datasets, runs, case detail and comparison. */

// ── benchmark evaluation pane ────────────────────────────────────────────────
// Dataset management (xlsx upload), run orchestration and result review.
// The backend does the heavy lifting; this pane polls run status and renders.

S.bench = { datasets: [], runs: [], models: [], detail: null, detailCases: null, compare: new Set(), pollTimer: null, cmp: null };

// Display mappings for run status and per-case verdicts. `passed` is a
// tri-state (1 = pass, 0 = fail, null = needs manual review), so it is never
// coerced to a boolean here.
function benchStatusText(status) {
  return status === 'running' ? '执行中' : status === 'done' ? '已完成' : status === 'error' ? '异常终止' : status;
}
function benchPassedText(p) {
  return p === 1 || p === true ? '通过' : p === 0 || p === false ? '未通过' : '待人工';
}
function benchPassedClass(p) {
  return p === 1 || p === true ? 'b-ok' : p === 0 || p === false ? 'b-fail' : 'b-pend';
}

// Fetch datasets and runs in parallel, repaint, then re-arm the poller (a
// previous run may have just finished).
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

// Repaint both blocks from S.bench state. The comparison selection lives in
// S.bench.compare (a Set of run ids) so it survives every re-render.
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

// The API takes JSON + base64 (not multipart), so the file is read as a data
// URL and only the payload after the comma is sent.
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

// One delegated handler for every `data-act` button in the pane; `data-id`
// carries the dataset/run id.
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

// `silent` is used by the poller: a transient failure during auto-refresh
// must not pop an alert over whatever the user is doing.
async function openBenchRun(id, silent) {
  try {
    const d = await api(`/api/bench/runs/${encodeURIComponent(id)}`);
    S.bench.detail = { kind: 'run', run: d.run, results: d.results };
    renderBenchDetail();
  } catch (err) {
    if (!silent) alert(`加载运行详情失败：${err.message}`);
  }
}

// `config_json` / `capabilities_json` come back as text on old rows and as
// objects on new ones; both shapes have to render.
function parseBenchJson(v) {
  if (!v) return {};
  if (typeof v === 'object') return v;
  try { return JSON.parse(v) || {}; } catch { return {}; }
}

// Read-only grid for one run. `pending` is derived because done / passed /
// failed are stored as independent counters.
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

// Token / latency line under the run summary. Token counters are hidden when
// the provider never reported usage, otherwise a hard 0 reads as "free".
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

// The detail slot renders three shapes — dataset cases, one run's results,
// or the multi-run comparison — selected by S.bench.detail.kind.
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

// Judge labels; anything unrecognised is presented as manual review.
function benchJudgeText(j) {
  return j === 'contains' ? '包含' : j === 'regex' ? '正则' : j === 'exact' ? '精确' : '人工';
}

// Fetched directly instead of via api(): the response is an xlsx blob, not
// the JSON envelope api() expects.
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
