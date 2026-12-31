'use strict';

/* panels/git — git pane: status, log, diff, and the mutating actions (stage,
   commit, fetch, pull, push, discard, stash, branch switch, AI commit message). */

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

// Human label for the XY code. X is the index side (staged) and Y the worktree
// side, so `A` reads as staged-new while a leading space plus `M` reads as plain
// modified.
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

// Status drives every other block (branch, change list, badge); the log is
// fetched in parallel and a failing log read only hides the history section.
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

// Full repaint from S.gitStatus / S.gitLog. The commit toolbar is rebuilt every
// time, so button disabled states are derived from status instead of patched.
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
    : `<div class="pane-title">最近提交 <span class="git-log-hint">· 点击展开文件明细</span></div>
       <div class="git-log">${S.gitLog.map((c) => `
         <div class="git-log-row" data-sha="${esc(c.sha)}" title="点击查看该提交改动的文件">
           <span class="git-log-caret">▸</span>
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
        <button class="git-btn" id="git-switch" title="切换到已有分支（本地分支或 origin/… 远端引用）">切分支</button>
        <button class="git-btn" id="git-create-branch" title="从选定基点新建分支并切换过去">新建分支</button>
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

  // Click a commit row → fetch this commit's changed-file list and show inline.
  pane.querySelectorAll('.git-log-row').forEach((row) => {
    row.onclick = async () => {
      const sha = row.dataset.sha;
      // Toggle: clicking the expanded commit collapses it again.
      if (row.classList.contains('open')) {
        row.classList.remove('open');
        const existing = row.nextElementSibling;
        if (existing && existing.classList.contains('git-commit-detail')) existing.remove();
        return;
      }
      // Only one commit detail open at a time.
      pane.querySelectorAll('.git-log-row.open').forEach((o) => {
        o.classList.remove('open');
        const next = o.nextElementSibling;
        if (next && next.classList.contains('git-commit-detail')) next.remove();
      });
      row.classList.add('open');
      const panel = document.createElement('div');
      panel.className = 'git-commit-detail';
      panel.innerHTML = '<div class="pane-empty">加载提交明细…</div>';
      row.after(panel);
      try {
        const d = await api(`/api/git/show?sha=${encodeURIComponent(sha)}`);
        panel.innerHTML = renderCommitDetail(d);
        panel._loaded = true;
      } catch (err) {
        panel.innerHTML = `<div class="pane-empty">读取提交明细失败：${esc(err.message)}</div>`;
      }
    };
  });
}

// Render the changed-file list for one commit. Uses the short stat summary +
// a per-file row with status glyph, path and +added/-deleted line counts.
function renderCommitDetail(data) {
  const files = data.files || [];
  const stats = data.stats || {};
  if (!files.length) {
    return '<div class="pane-empty">该提交没有文件变更（例如空提交或合并提交）</div>';
  }
  const head = `<div class="git-diff-head">${stats.files || files.length} 个文件变更 · +${stats.added || 0} / −${stats.deleted || 0}</div>`;
  return head + files.map((f) => {
    const status = (f.status || '?').charAt(0);
    const cls = status === 'A' ? 'added' : status === 'D' ? 'deleted' : 'modified';
    const icon = GIT_STATUS_ICON[status] || '?';
    let counts = '';
    if (f.binary) {
      counts = '<span class="git-file-count binary">二进制</span>';
    } else {
      counts = `<span class="git-file-count add">+${f.added || 0}</span>`
             + `<span class="git-file-count del">−${f.deleted || 0}</span>`;
    }
    return `<div class="git-commit-file" title="${esc(f.path)}">
      <span class="git-change-icon ${cls}">${icon}</span>
      <span class="git-commit-file-path">${esc(f.path)}</span>
      ${counts}
    </div>`;
  }).join('');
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

// Single entry point for every mutating action: optional confirm, busy state on
// the clicked button, one-shot recovery for a missing identity or remote (then
// retry), and a final refresh so the pane reflects whatever the server did.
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

  // New branch: modal (the base list comes from the server).
  const createBranchBtn = $id('git-create-branch');
  if (createBranchBtn) createBranchBtn.onclick = () => openCreateBranchDialog();
}

// Split a unified diff into display lines. File headers (`---` / `+++`) are
// dropped by staying outside a hunk; a no-newline marker becomes a meta row.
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

// Both sides of one file: the staged section first, then the worktree. Binary
// files short-circuit because a byte diff is meaningless in a text panel.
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
