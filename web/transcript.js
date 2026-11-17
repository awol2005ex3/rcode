'use strict';

/* transcript — conversation DOM: replay/live event application over SSE,
   tool cards, approval cards, inline diff summaries. applyEvent() is shared
   by replay and live events, so every branch must be idempotent and
   null-safe (elements may not exist yet or may have been replaced). */

let scrollScheduled = false;
function scrollToBottom() {
  if (scrollScheduled) return;
  scrollScheduled = true;
  requestAnimationFrame(() => {
    const t = $('#transcript');
    t.scrollTop = t.scrollHeight;
    scrollScheduled = false;
  });
}

function transcriptEl() {
  let inner = $('#transcript-inner');
  if (!inner) {
    const empty = $('#empty-state');
    if (empty) empty.remove();
    inner = document.createElement('div');
    inner.className = 'transcript-inner';
    inner.id = 'transcript-inner';
    $('#transcript').appendChild(inner);
  }
  return inner;
}

function appendNode(node) { transcriptEl().appendChild(node); scrollToBottom(); return node; }

function appendHtml(html, className = 'msg') {
  const node = document.createElement('div');
  node.className = className;
  node.innerHTML = html;
  return appendNode(node);
}

function appendNote(text, kind = '') {
  appendHtml(`<span>${esc(text)}</span>`, `system-note ${kind}`);
}

// A streaming message node may have been replaced (session switch / replay),
// so never assume its markdown child still exists.
function streamingMd() {
  if (!S.streaming || !S.streaming.el) return null;
  return S.streaming.el.querySelector('.md');
}

function resetTranscript() {
  $('#transcript').innerHTML = EMPTY_HTML;
  bindSuggestions();
}

function bindSuggestions() {
  $$('.suggestion').forEach((btn) => {
    btn.onclick = () => { $('#prompt').value = btn.textContent.trim(); sendPrompt(); };
  });
}

function connect(id) {
  const url = `/api/sessions/${encodeURIComponent(id)}/events?since=${S.lastSeq}`;
  const es = new EventSource(url);
  S.es = es;
  EVENT_KINDS.forEach((kind) => {
    es.addEventListener(kind, (raw) => {
      let event;
      try { event = JSON.parse(raw.data); } catch (_) { return; }
      try { applyEvent(event); } catch (err) { console.warn('event render failed', kind, err); }
    });
  });
  es.onopen = () => { $('#composer-hint').textContent = 'rpi-agent · 事件流已连接'; };
  es.onerror = () => { $('#composer-hint').textContent = '连接中断，自动重连中…'; };
}

// ── event application (also used for replay) ───────────────────────────────
function applyEvent(event) {
  if (event.type === 'replay_end') {
    if (S.replaying) {
      // An approval left open by a previous process can no longer be answered.
      for (const [rid, card] of S.approvals) {
        const actions = card.querySelector('.approval-actions');
        if (actions) actions.innerHTML = '<span class="hint">审批已失效，请重新发起任务</span>';
        card.style.opacity = '.72';
        card.dataset.resolved = '1';
        S.approvals.delete(rid);
      }
    }
    S.replaying = false;
    setState(event.payload && event.payload.running ? 'running' : 'idle',
      event.payload && event.payload.running ? '运行中（已恢复）' : '空闲');
    $('#composer-hint').textContent = 'rpi-agent · 事件流已连接';
    // The replay covers the persisted transcript, so the stats pane (which reads
    // the same rows) is now valid — refresh it only when that tab is showing.
    if (S.tab === 'context') loadContextStats();
    renderDiagrams(document.getElementById('transcript-inner')).catch(() => {});
    return;
  }
  if (!event.seq || event.seq <= S.lastSeq) return;
  S.lastSeq = event.seq;
  const p = event.payload || {};

  switch (event.type) {
    case 'session_created':
      appendNote(`会话已创建 · 工作区 ${p.workspace || ''}`);
      break;
    case 'user_message':
      {
        const imgs = Number(p.image_count) || 0;
        const thumb = imgs > 0
          ? `<span class="img-attached" title="${imgs} 张图片附件">🖼 ${imgs}</span>`
          : '';
        const node = appendHtml(`<div class="bubble"><span class="who">你</span>${thumb}${esc(p.text || '')}</div>`, 'msg msg-user');
        const entry = tracePush('user', { text: p.text || '' });
        entry.dom = `trace-${entry.order}`;
        node.id = entry.dom;
        S.streaming = null;
      }
      break;
    case 'status':
      setState(p.state, p.text);
      // status fires often (running / retry / idle); the trajectory only marks
      // turn boundaries, handled by turn_start / agent_end below.
      if (p.state === 'idle' && S.thinkingEntry) {
        traceEnd(S.thinkingEntry); S.thinkingEntry = null;
      }
      if (p.state === 'idle') traceClose();
      break;
    case 'turn_start':
      if (S.thinkingEntry) { traceEnd(S.thinkingEntry); S.thinkingEntry = null; }
      tracePush('context', { text: '新的推理轮次' });
      break;
    case 'message_start':
      if (p.kind === 'assistant') {
        // A reasoning block, if any, is complete once prose starts.
        if (S.thinkingEntry) { traceEnd(S.thinkingEntry); S.thinkingEntry = null; }
        const node = appendHtml(
          `<div class="who">rcode</div><div class="md"><span class="caret"></span></div>`,
          'msg msg-assistant');
        S.streaming = { el: node, text: '' };
        // Register the assistant reply on the trajectory; deltas update it in place.
        const entry = tracePush('assistant', { text: '' });
        entry.dom = `trace-${entry.order}`;
        node.id = entry.dom;
        S.streaming.traceEntry = entry;
      }
      break;
    case 'message_delta':
      if (S.streaming) {
        S.streaming.text += p.delta || '';
        const target = streamingMd();
        if (target) target.innerHTML = md(S.streaming.text) + '<span class="caret"></span>';
        scrollToBottom();
        if (S.streaming.traceEntry) {
          S.streaming.traceEntry.text = S.streaming.text;
          scheduleTimeline();
        }
      }
      break;
    case 'message_end':
      if (p.kind === 'assistant') {
        if (!S.streaming) {
          const node = appendHtml(`<div class="who">rcode</div><div class="md"></div>`, 'msg msg-assistant');
          S.streaming = { el: node, text: '' };
          const entry = tracePush('assistant', { text: '' });
          entry.dom = `trace-${entry.order}`;
          node.id = entry.dom;
          S.streaming.traceEntry = entry;
        }
        const target = streamingMd();
        if (target) { target.innerHTML = md(p.text || S.streaming.text); renderDiagrams(target).catch(() => {}); }
        if (S.streaming.traceEntry) {
          S.streaming.traceEntry.text = p.text || S.streaming.text;
          traceEnd(S.streaming.traceEntry);
        }
        S.streaming = null;
        scrollToBottom();
      }
      break;
    case 'thinking_delta': {
      // Reasoning stream — one trajectory row that grows in place.
      if (!S.thinkingEntry) {
        const entry = tracePush('thinking', { text: '' });
        S.thinkingEntry = entry;
      }
      S.thinkingEntry.text = (S.thinkingEntry.text || '') + (p.delta || '');
      scheduleTimeline();
      break;
    }
    case 'tool_start':
      startTool(p);
      break;
    case 'tool_update': {
      const item = S.toolIndex.get(p.id);
      if (item) {
        item.result = p.partial;
        item.text = resultText(p.partial);
        updateToolCard(item);
      }
      break;
    }
    case 'tool_end': {
      let item = S.toolIndex.get(p.id);
      if (!item) item = startTool({ id: p.id, name: p.name, args: {} });
      item.state = p.is_error ? 'err' : 'ok';
      item.duration = p.duration_ms || 0;
      item.result = p.result;
      item.text = resultText(p.result);
      updateToolCard(item);
      renderTimeline();
      // Reflect the settled state on the trajectory row; its duration comes
      // from startedAt/endedAt (set by traceEnd), matching the other rows.
      if (item.traceEntry) {
        const entry = tracePush('tool', {
          name: item.name, args: item.args, state: item.state,
          text: item.text,
        }, `tool-${item.id}`);
        traceEnd(entry);
      }
      break;
    }
    case 'approval_request':
      showApproval(p);
      break;
    case 'approval_resolved':
      resolveApprovalCard(p);
      break;
    case 'diff':
      addDiff(event.seq, p.diff || {});
      break;
    case 'compaction':
      appendNote(`上下文已压缩：${p.compacted ?? '?'} 条历史 → 1 条摘要（${fmtNum(p.before_tokens)} → ${fmtNum(p.after_tokens)} tokens）`, 'warn');
      if (S.tab === 'context') loadContextStats();
      break;
    case 'agent_end':
      if (S.thinkingEntry) { traceEnd(S.thinkingEntry); S.thinkingEntry = null; }
      if (S.streaming) {
        const target = streamingMd();
        if (target) { target.innerHTML = md(S.streaming.text); renderDiagrams(target).catch(() => {}); }
        S.streaming = null;
      }
      // The run is over: close any trailing instantaneous step (a final diff /
      // context note) so nothing is left stuck at "进行中".
      traceClose();
      // A finished run may have added a model turn with real usage, so the
      // stats pane is now stale — refresh it when that tab is showing.
      if (S.tab === 'context') loadContextStats();
      break;
    case 'error':
      appendNote(p.message || '发生错误', 'error');
      break;
    case 'cancelled':
      appendNote(p.text || '任务已中断', 'warn');
      setState('idle', '已中断');
      break;
    case 'agents_loaded': {
      const skills = (p.skills || []).length;
      const mcpTools = (p.mcp_tools || []).length;
      const problems = (p.errors || []).length;
      // Keep the real per-server build report: the capabilities pane renders it
      // as connection status, which is the only place it is visible at all.
      S.buildServers = new Map((p.mcp_servers || []).map((s) => [s.name, s]));
      S.buildErrors = p.errors || [];
      S.buildAt = event.ts || 0;
      let note = `已加载 ${skills} 个技能、${mcpTools} 个 MCP 工具`;
      if (p.agents_md_bytes > 0) {
        const kb = (p.agents_md_bytes / 1024).toFixed(1);
        note += `、AGENTS.md（${kb} KiB）`;
      }
      if (problems) note += `（${problems} 条配置或连接提示，见「能力」面板）`;
      appendNote(note, problems ? 'warn' : '');
      if (S.tab === 'agents') loadCapabilities();
      break;
    }
    default:
      break;
  }
}

// ── tool cards ─────────────────────────────────────────────────────────────
function startTool(p) {
  const item = {
    id: p.id || `t-${++S.domCounter}`, name: p.name || 'tool', args: p.args || {},
    state: 'run', duration: 0, text: '', dom: `toolcard-${++S.domCounter}`,
    order: S.tools.length + 1,
  };
  S.tools.push(item);
  S.toolIndex.set(item.id, item);
  // Mirror the tool call onto the trajectory as a kind='tool' entry.
  const entry = tracePush('tool', {
    name: item.name, args: item.args, state: 'run',
    id: item.id,
  }, `tool-${item.id}`);
  item.traceEntry = entry;
  entry.dom = item.dom;
  const card = document.createElement('div');
  card.className = 'tool-card pending';
  card.id = item.dom;
  item.el = card;
  updateToolCard(item);
  appendNode(card);
  renderTimeline();
  return item;
}

function updateToolCard(item) {
  const open = item.el.classList.contains('open');
  const cls = item.state === 'run' ? 'pending' : item.state === 'err' ? 'error' : 'done';
  const stateText = { run: '运行中', ok: '完成', err: '失败', wait: '待批准' }[item.state] || '运行中';
  const stateCls = { run: 'run', ok: 'ok', err: 'err', wait: 'wait' }[item.state] || 'run';
  const args = JSON.stringify(item.args, null, 2);
  item.el.className = `tool-card ${cls}${open ? ' open' : ''}`;
  // Frontend plugins may replace the "output" section with custom HTML.
  // Fall back to the escaped <pre> when no plugin claims this tool or when
  // rendering throws (renderToolOutput is null-safe).
  item._pluginEntry = null;
  const pluginHtml = typeof renderToolOutput === 'function' ? renderToolOutput(item) : null;
  const outputHtml = pluginHtml !== null
    ? pluginHtml
    : `<pre>${esc(item.text || '（暂无输出）')}</pre>`;
  item.el.innerHTML = `
    <div class="tool-head">
      <span class="tool-glyph">${glyph(item.name)}</span>
      <span class="tool-name">${esc(item.name)}</span>
      <span class="tool-summary">${esc(argSummary(item.name, item.args))}</span>
      ${item.state === 'ok' || item.state === 'err' ? `<span class="tool-ms">${fmtMs(item.duration)}</span>` : ''}
      <span class="tool-status ${stateCls}">${stateText}</span>
    </div>
    <div class="tool-body">
      <div class="tool-label">参数</div>
      <pre>${esc(args)}</pre>
      <div class="tool-label">输出</div>
      ${outputHtml}
    </div>`;
  const head = item.el.querySelector('.tool-head');
  if (head) head.onclick = () => item.el.classList.toggle('open');
  if (typeof mountToolOutput === 'function') mountToolOutput(item);
}

// ── approvals ──────────────────────────────────────────────────────────────
function showApproval(p) {
  const item = S.toolIndex.get(p.tool_call_id);
  if (item && item.state === 'run') {
    item.state = 'wait'; updateToolCard(item); renderTimeline();
    if (item.traceEntry) tracePush('tool', { name: item.name, args: item.args, state: 'wait' }, `tool-${item.id}`);
  }
  const card = document.createElement('div');
  card.className = 'approval-card';
  card.dataset.requestId = p.request_id;
  card.innerHTML = `
    <div class="approval-head">&#9888; 需要批准：${esc(p.reason || '敏感操作')}
      <span class="pill">${esc(p.tool_name || '')}</span></div>
    <p>Agent 请求执行 <strong>${esc(p.tool_name)}</strong>，确认后才会在工作区实际运行。</p>
    <pre>${esc(JSON.stringify(p.args || {}, null, 2))}</pre>
    <div class="approval-actions">
      <button class="btn small allow" data-allow="1">允许执行</button>
      <button class="btn small" data-allow="0">拒绝</button>
      <span class="spacer"></span>
      <span class="hint">可在设置中开启自动批准</span>
    </div>`;
  const rid = p.request_id;
  if (S.replaying) {
    // Historical approvals from the replay must not look actionable.
    const actions = card.querySelector('.approval-actions');
    if (actions) actions.innerHTML = '<span class="hint">历史审批 · 仅回放</span>';
  } else {
    card.querySelectorAll('button[data-allow]').forEach((btn) => {
      btn.onclick = async () => {
        const allow = btn.dataset.allow === '1';
        btn.disabled = true;
        try {
          const res = await api(`/api/sessions/${encodeURIComponent(S.currentId)}/approve`, {
            method: 'POST', body: JSON.stringify({ request_id: rid, allow }),
          });
          // `approval_resolved` may arrive over SSE before this response.
          // The card can already be settled, so stay idempotent and null-safe.
          if (card.dataset.resolved !== '1') {
            const actions = card.querySelector('.approval-actions');
            if (actions) {
              actions.innerHTML = `<span class="hint">${
                res && res.ok === false ? '该审批已处理' : allow ? '已批准，等待执行…' : '已拒绝'
              }</span>`;
            }
          }
        } catch (err) {
          appendNote(`审批提交失败：${err.message}`, 'error');
          btn.disabled = false;
        }
      };
    });
  }
  S.approvals.set(rid, card);
  appendNode(card);
}

function resolveApprovalCard(p) {
  const card = S.approvals.get(p.request_id);
  if (card) {
    // Keep the `.approval-actions` container alive: the in-flight approve
    // request may resolve after this SSE event and still writes into it.
    card.dataset.resolved = '1';
    card.style.opacity = '.72';
    const head = card.querySelector('.approval-head');
    if (head) {
      head.innerHTML = `${p.allow ? '✓ 已批准' : '✕ 未执行'} · ${esc(p.reason || '')}
        <span class="pill">${esc(p.tool_name || '')}</span>`;
    }
    const actions = card.querySelector('.approval-actions');
    if (actions) {
      actions.innerHTML = `<span class="hint">${p.allow ? '工具已开始执行' : '已拒绝，工具未执行'}</span>`;
    }
    S.approvals.delete(p.request_id);
  }
  const item = S.toolIndex.get(p.tool_call_id);
  if (item && item.state === 'wait') {
    item.state = 'run'; updateToolCard(item); renderTimeline();
    if (item.traceEntry) tracePush('tool', { name: item.name, args: item.args, state: 'run' }, `tool-${item.id}`);
  }
}

// ── diffs ──────────────────────────────────────────────────────────────────
function addDiff(seq, diff) {
  S.diffs.push({ seq, diff });
  $('#badge-diffs').textContent = S.diffs.length;
  const card = appendHtml(`
    <span class="d-tag">DIFF</span>
    <span class="d-path">${esc(diff.path || '')}</span>
    <span class="add">+${diff.added || 0}</span>
    <span class="del">-${diff.removed || 0}</span>`, 'diff-summary');
  card.onclick = () => {
    switchTab('changes');
    setTimeout(() => {
      const target = document.getElementById(`change-${seq}`);
      if (target) { target.classList.add('open'); target.scrollIntoView({ behavior: 'smooth', block: 'center' }); }
    }, 30);
  };
  renderChanges();
}
