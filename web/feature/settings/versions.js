'use strict';

/* settings/versions.js — per-capability version history: list, preview,
   rollback and a minimal side-by-side line diff. Works for both global
   (config.sqlite) and workspace-scoped entries. */

/// Base path for a capability's version endpoints. Workspace entries live in
/// workspace.sqlite under /api/capabilities/workspace; global entries in
/// config.sqlite under /api/capabilities. Both expose the same version shape.
function versionBase(p) {
  const prefix = p.scope === 'workspace' ? '/api/capabilities/workspace' : '/api/capabilities';
  // The global settings list calls the skill kind "skill" (singular) while the
  // REST segment is "skills"; workspace lists already use the plural form.
  const seg = p.scope === 'workspace' ? p.kind : (p.kind === 'mcp' ? 'mcp' : 'skills');
  return `${prefix}/${seg}/${p.item.id}`;
}

async function openVersionPanel(kind, idx, scope = 'global') {
  const list = scope === 'workspace'
    ? ((S.workspaceCaps || {})[kind] || [])
    : (kind === 'mcp' ? S.managed.mcp : S.managed.skills);
  const item = list[idx];
  if (!item || !item.id) return;
  try {
    const p = { kind, item, scope };
    const r = await api(`${versionBase(p)}/versions`);
    S.versionPanel = { kind, item, scope, versions: r.versions || [] };
    renderVersionPanel();
  } catch (err) {
    appendNote(`读取版本历史失败：${err.message}`, 'error');
  }
}

function renderVersionPanel() {
  const el = $('#version-panel');
  if (!el) return;
  const p = S.versionPanel;
  if (!p) { el.innerHTML = ''; el.classList.add('hidden'); return; }
  el.classList.remove('hidden');
  el.innerHTML = `
    <div class="vp-head">
      <strong>${esc(p.item.name)} · 版本历史</strong>
      <button id="vp-close" class="icon-btn">✕</button>
    </div>
    <div class="vp-body">
      <div class="vp-list">
        ${p.versions.map((v) => `
          <div class="vp-row" data-version="${v.version}">
            <label title="基准"><input type="radio" name="vp-base" value="${v.version}" ${v.version === p.item.active_version ? 'checked' : ''} /></label>
            <label title="对比"><input type="radio" name="vp-compare" value="${v.version}" /></label>
            <div class="vp-meta">
              <strong>v${v.version}</strong>
              <span>${esc(v.note || '')}</span>
              <small>${esc(v.created_by || '')} · ${new Date(v.created_at).toLocaleString()}</small>
            </div>
            <div class="vp-acts">
              <button class="btn ghost small" data-act="preview" data-v="${v.version}">预览</button>
              <button class="btn ghost small" data-act="rollback" data-v="${v.version}">回滚</button>
            </div>
          </div>`).join('')}
      </div>
      <div class="vp-legend">
        <button class="btn ghost small" id="vp-diff">对比选中两个版本</button>
      </div>
      <div id="vp-diff-out" class="vp-diff"></div>
    </div>`;
  $('#vp-close').onclick = () => {
    S.versionPanel = null;
    renderVersionPanel();
  };
  el.querySelectorAll('[data-act=preview]').forEach((btn) => {
    btn.onclick = () => previewVersion(p, Number(btn.dataset.v));
  });
  el.querySelectorAll('[data-act=rollback]').forEach((btn) => {
    btn.onclick = async () => {
      const v = Number(btn.dataset.v);
      if (!confirm(`回滚到 v${v}？将创建一个指向该版本内容的新版本，历史保留`)) return;
      try {
        await api(`${versionBase(p)}/rollback`, {
          method: 'POST',
          body: JSON.stringify({ version: v }),
        });
        appendNote(`已回滚到 v${v}`);
        if (p.scope === 'workspace') {
          await loadWorkspaceCapabilities();
        } else if (p.kind === 'mcp') {
          await loadManagedMcp();
        } else {
          await loadManagedSkills();
        }
        await loadCapabilities();
        S.versionPanel = null;
        renderVersionPanel();
      } catch (err) {
        appendNote(`回滚失败：${err.message}`, 'error');
      }
    };
  });
  $('#vp-diff').onclick = () => diffVersions(p);
}

async function previewVersion(p, v) {
  try {
    const r = await api(`${versionBase(p)}/versions/${v}`);
    const el = $('#vp-diff-out');
    if (!el) return;
    if (p.kind === 'mcp') {
      el.innerHTML = `<h4>v${v} 配置</h4><pre>${esc(JSON.stringify(r.config || {}, null, 2))}</pre>`;
    } else {
      el.innerHTML = `<h4>v${v} SKILL.md</h4><pre>${esc(r.body || '')}</pre>`;
    }
  } catch (err) {
    appendNote(`读取版本失败：${err.message}`, 'error');
  }
}

async function diffVersions(p) {
  const base = document.querySelector('input[name=vp-base]:checked')?.value;
  const cmp = document.querySelector('input[name=vp-compare]:checked')?.value;
  if (!base || !cmp) {
    appendNote('请先选择基准和对比版本', 'error');
    return;
  }
  if (base === cmp) {
    appendNote('请选择两个不同的版本', 'error');
    return;
  }
  try {
    const [a, b] = await Promise.all([
      api(`${versionBase(p)}/versions/${base}`),
      api(`${versionBase(p)}/versions/${cmp}`),
    ]);
    const textA = p.kind === 'mcp' ? JSON.stringify(a.config || {}, null, 2) : (a.body || '');
    const textB = p.kind === 'mcp' ? JSON.stringify(b.config || {}, null, 2) : (b.body || '');
    const out = $('#vp-diff-out');
    if (!out) return;
    out.innerHTML = `
      <h4>v${base} → v${cmp}</h4>
      <div class="diff-view">${renderDiffHtml(textA, textB)}</div>`;
  } catch (err) {
    appendNote(`对比失败：${err.message}`, 'error');
  }
}

/// Minimal line-diff HTML: removals red, additions green, common lines dim.
function renderDiffHtml(textA, textB) {
  const a = String(textA || '').split('\n');
  const b = String(textB || '').split('\n');
  const maxLen = Math.max(a.length, b.length);
  const rows = [];
  for (let i = 0; i < maxLen; i++) {
    const la = a[i];
    const lb = b[i];
    if (la === lb) {
      rows.push(`<div class="diff-line same"><span class="ln">${i + 1}</span><span>${esc(la ?? '')}</span></div>`);
    } else {
      if (la !== undefined) rows.push(`<div class="diff-line del"><span class="ln">-${i + 1}</span><span>${esc(la)}</span></div>`);
      if (lb !== undefined) rows.push(`<div class="diff-line add"><span class="ln">+${i + 1}</span><span>${esc(lb)}</span></div>`);
    }
  }
  return rows.join('');
}
