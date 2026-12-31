'use strict';

/* panels/git-dialogs — git modals: identity, add remote / remote manager,
   multi-remote push picker and branch switcher. */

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
      // Push needs a committer identity. Offer the dialog once and then retry
      // the same selection, instead of making the user reopen the picker.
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

// Branch picker is a plain prompt instead of a modal: the list is short and
// the user may type any ref, including a remote one that creates a tracking
// branch. A dirty tree asks for confirmation because checkout can clobber
// local changes.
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

// New branch: name + base. The base list comes from the server, so the picker
// has to be a modal (a prompt cannot show it). Uncommitted changes follow the
// new branch — nothing is lost, so no confirmation is needed.
async function openCreateBranchDialog() {
  let data;
  try {
    data = await api('/api/git/branches');
  } catch (err) {
    appendNote(`读取分支失败：${err.message}`, 'error');
    return;
  }
  const st = S.gitStatus || {};
  const head = st.detached ? '当前 HEAD（游离）' : `当前 HEAD（${st.branch}）`;
  const baseOptions = [
    `<option value="">${esc(head)}</option>`,
    ...(data.local || []).filter((b) => !b.current).map((b) => `<option value="${esc(b.name)}">${esc(b.name)}</option>`),
    ...(data.remote || []).map((b) => `<option value="${esc(b.name)}">${esc(b.name)}（远端）</option>`),
  ].join('');

  const overlay = document.createElement('div');
  overlay.className = 'modal';
  overlay.innerHTML = `
    <div class="modal-card" style="width:min(460px,92vw);">
      <div class="modal-head">
        <div>
          <h2>新建分支</h2>
          <p>从基点创建新分支并切换过去，未提交的改动会一起带过去</p>
        </div>
        <button class="icon-btn" title="关闭">✕</button>
      </div>
      <div class="modal-body">
        <label class="git-remote-row" title="分支名">
          <span class="git-remote-name">分支名</span>
          <input type="text" id="git-new-branch-name" class="git-select" placeholder="例如 feature/login" style="flex:1;max-width:none;" />
        </label>
        <label class="git-remote-row" title="基点">
          <span class="git-remote-name">基点</span>
          <select id="git-new-branch-base" class="git-select" style="flex:1;max-width:none;">${baseOptions}</select>
        </label>
      </div>
      <div class="modal-foot">
        <div style="display:flex;gap:8px;">
          <button class="git-btn" id="git-new-branch-cancel">取消</button>
          <button class="git-btn primary" id="git-new-branch-save">创建并切换</button>
        </div>
      </div>
    </div>`;
  document.body.appendChild(overlay);
  const nameEl = overlay.querySelector('#git-new-branch-name');
  const baseEl = overlay.querySelector('#git-new-branch-base');
  const saveBtn = overlay.querySelector('#git-new-branch-save');
  const close = () => overlay.remove();
  overlay.querySelector('.icon-btn').onclick = close;
  overlay.querySelector('#git-new-branch-cancel').onclick = close;
  overlay.onclick = (e) => { if (e.target === overlay) close(); };
  nameEl.onkeydown = (e) => { if (e.key === 'Enter') saveBtn.click(); };
  saveBtn.onclick = async () => {
    const branch = nameEl.value.trim();
    if (!branch) { appendNote('分支名不能为空', 'error'); return; }
    saveBtn.disabled = true;
    saveBtn.textContent = '创建中…';
    try {
      await api('/api/git/create-branch', {
        method: 'POST', body: JSON.stringify({ branch, base: baseEl.value }),
      });
      appendNote(`已创建并切换到分支 ${branch}`);
      close();
      await loadGit();
    } catch (err) {
      const msg = err.message === 'branch-exists' ? `分支 ${branch} 已存在`
        : err.message === 'invalid-branch' ? '分支名无效'
        : err.message === 'invalid-base' ? '基点无效'
        : err.message;
      appendNote(`新建分支失败：${msg}`, 'error');
      saveBtn.disabled = false;
      saveBtn.textContent = '创建并切换';
    }
  };
}
