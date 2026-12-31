'use strict';

/* transcript — conversation DOM: replay/live event application over SSE,
   tool cards, approval cards, inline diff summaries. applyEvent() is shared
   by replay and live events, so every branch must be idempotent and
   null-safe (elements may not exist yet or may have been replaced). */

// Auto-follow only while the user is parked at the bottom. A streaming
// reasoning block grows a node per delta; without this guard every delta
// re-pinned the viewport to the bottom, so scrolling up to read an earlier turn
// was impossible. `stuck` only clears on an upward scroll (wheel, PgUp, or a
// scrollbar drag) and is restored as soon as the view is back at the bottom,
// so content growth alone never cancels the follow.
let scrollScheduled = false;
let stuck = true;
let lastTop = 0;
// Streaming ACP message chunks accumulate into one bubble in the main chat.
// The bubble is closed whenever the ACP step order really breaks (a tool call,
// a plan / mode change, a new takeover) so each burst of text gets its own
// bubble at its true position — interleaved with the tool cards — instead of
// all landing in the first one.
let acpBubble = null;
let acpBubbleText = '';

function closeAcpBubble() {
  acpBubble = null;
  acpBubbleText = '';
}

function appendAcpMessage(text) {
  if (!text) return;
  if (!acpBubble || !acpBubble.isConnected) {
    acpBubble = appendHtml('<div class="who">ACP</div><div class="md"></div>', 'msg msg-assistant');
    acpBubbleText = '';
  }
  acpBubbleText += text;
  const target = acpBubble.querySelector('.md');
  if (target) target.innerHTML = md(acpBubbleText);
  scrollToBottom();
}

function nearBottom(t, slack = 60) {
  return t.scrollHeight - t.scrollTop - t.clientHeight <= slack;
}

function bindScrollStick() {
  const t = $('#transcript');
  if (!t || t.scrollStuckBound) return;
  t.scrollStuckBound = true;
  lastTop = t.scrollTop;
  t.addEventListener('scroll', () => {
    const top = t.scrollTop;
    if (nearBottom(t)) stuck = true;
    else if (top < lastTop - 1) stuck = false;
    lastTop = top;
  }, { passive: true });
}

function scrollToBottom(force) {
  bindScrollStick();
  if (!force && !stuck) return;
  stuck = true;
  if (scrollScheduled) return;
  scrollScheduled = true;
  requestAnimationFrame(() => {
    scrollScheduled = false;
    const t = $('#transcript');
    if (!t) return;
    t.scrollTop = t.scrollHeight;
    lastTop = t.scrollTop;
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

/// Live reasoning block in the chat stream. <details> keeps long thinking
/// collapsible once it finishes; while streaming it stays open and grows in
/// place (textContent only, so reasoning text is never parsed as HTML).
///
/// Positioning guard: a reasoning model often streams its thinking AFTER the
/// prose deltas have already started, so the events arrive in the order
/// text… then thinking. A plain append would drop the reasoning BELOW the
/// answer it actually explains. So anchor the card immediately ABOVE the
/// current assistant reply (`S.streaming.el`); only when nothing is streaming
/// yet do we append at the end. Reusing a connected card keeps one thinking
/// segment growing in place instead of stacking duplicates.
function showThinking(delta, model) {
  let card = S.thinkingCard;
  if (!(card && card.isConnected)) {
    card = document.createElement('div');
    card.className = 'msg msg-thinking';
    const who = model ? `RCODE · 思考过程 · ${esc(model)}` : 'RCODE · 思考过程';
    card.innerHTML = `<details class="think-card" open>
        <summary><span class="think-who">${who}</span><span class="think-state">进行中…</span></summary>
        <div class="think-body"><pre></pre></div>
      </details>`;
    const proseEl = S.streaming && S.streaming.el;
    if (proseEl && proseEl.isConnected) transcriptEl().insertBefore(card, proseEl);
    else appendNode(card);
    S.thinkingCard = card;
  }
  const pre = card.querySelector('pre');
  if (pre) pre.textContent = (pre.textContent || '') + delta;
  scrollToBottom();
}

/// Finalize the open reasoning block together with its trajectory row. Called
/// at every turn boundary so neither is left showing "进行中" after the run
/// moves on. Null-safe: replay may switch sessions between any two events.
function endThinking() {
  closeAcpBubble();
  if (S.thinkingEntry) {
    traceEnd(S.thinkingEntry);
    S.thinkingEntry = null;
  }
  if (S.thinkingCard) {
    const state = S.thinkingCard.querySelector('.think-state');
    if (state) state.textContent = '已完成';
    // Leave it expanded: the reasoning is capped by CSS and stays readable;
    // the user can still collapse it from the summary if they want it out of the way.
    S.thinkingCard = null;
  }
}

function resetTranscript() {
  closeAcpBubble();
  $('#transcript').innerHTML = EMPTY_HTML;
  S.subagents.clear();
  stuck = true; // a fresh transcript starts pinned to the bottom
  bindSuggestions();
}

/// Toggle a marker class on the scroll container so CSS can skip entrance
/// animations for the hundreds of nodes a historical replay appends at once.
/// Kept in sync with S.replaying at both ends of the replay window.
function setReplaying(on) {
  const t = $('#transcript');
  if (t) t.classList.toggle('replaying', !!on);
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
      setReplaying(false);
      // An approval left open by a previous process can no longer be answered.
      for (const [rid, card] of S.approvals) {
        const actions = card.querySelector('.approval-actions');
        if (actions) actions.innerHTML = '<span class="hint">审批已失效，请重新发起任务</span>';
        card.style.opacity = '.72';
        card.dataset.resolved = '1';
        S.approvals.delete(rid);
      }
      // Same for unanswered questions replayed from a previous process.
      for (const [rid, card] of S.questions) {
        const actions = card.querySelector('.question-actions');
        if (actions) actions.innerHTML = '<span class="hint">提问已失效，请重新发起任务</span>';
        card.style.opacity = '.72';
        card.dataset.resolved = '1';
        card.querySelectorAll('.qopt').forEach((el) => { el.disabled = true; });
      }
      S.questions.clear();
    }
    S.replaying = false;
    // A sidebar search hit opened this session: the transcript only exists once
    // the replay landed, so scroll to the matched event now (search.js).
    if (S.pendingJump && S.pendingJump.sessionId === S.currentId) {
      const seq = Number(S.pendingJump.seq) || 0;
      S.pendingJump = null;
      setTimeout(() => { if (typeof revealSearchHit === 'function') revealSearchHit(seq); }, 80);
    }
    setState(event.payload && event.payload.running ? 'running' : 'idle',
      event.payload && event.payload.running ? '运行中（已恢复）' : '空闲');
    // Keep the sidebar dot in step with the recovered run state.
    syncSessionRunning(S.currentId, !!(event.payload && event.payload.running));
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
    case 'forked':
      {
        const from = p.from ? `「${esc(p.title || p.from)}」` : '另一会话';
        const scope = p.messages == null
          ? '完整历史'
          : `截至第 ${Number(p.messages) || 0} 条消息`;
        appendNote(`已从 ${from} 派生 · 继承${scope}，此后独立演进`);
      }
      break;
    case 'user_message':
      {
        endThinking();
        const imgs = Number(p.image_count) || 0;
        const thumb = imgs > 0
          ? `<span class="img-attached" title="${imgs} 张图片附件">🖼 ${imgs}</span>`
          : '';
        const node = appendHtml(`<div class="bubble"><span class="who">你</span>${thumb}${esc(p.text || '')}</div>`, 'msg msg-user');
        // A new question always jumps to the bottom, even if the user had
        // scrolled up to read history before typing.
        scrollToBottom(true);
        const entry = tracePush('user', { text: p.text || '', model: p.model || '' });
        entry.dom = `trace-${entry.order}`;
        node.id = entry.dom;
        // Event seq stamped for the sidebar full-text search: a hit carries the
        // seq of the event its text came from, so a click can scroll here.
        node.dataset.seq = String(event.seq);
        S.streaming = null;
        // A new user turn starts a fresh checklist (dsh todo semantics).
        S.todos = [];
        renderTodos();
        renderTodosPane();
      }
      break;
    case 'status':
      setState(p.state, p.text);
      // Mirror the run state onto the sidebar session list.
      syncSessionRunning(S.currentId, p.state === 'running' || p.state === 'retry');
      // status fires often (running / retry / idle); the trajectory only marks
      // turn boundaries, handled by turn_start / agent_end below.
      if (p.state === 'idle') endThinking();
      if (p.state === 'idle') traceClose();
      break;
    case 'turn_start':
      endThinking();
      tracePush('context', { text: '新的推理轮次' });
      break;
    case 'message_start':
      if (p.kind === 'assistant') {
        // A reasoning block, if any, is complete once prose starts.
        endThinking();
        const node = appendHtml(
          `<div class="who">rcode</div><div class="md"><span class="caret"></span></div>`,
          'msg msg-assistant');
        S.streaming = { el: node, text: '' };
        // Register the assistant reply on the trajectory; deltas update it in place.
        if (p.model) S.traceModel = p.model;
        const entry = tracePush('assistant', { text: '', model: p.model || '' });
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
          refreshTraceRow(S.streaming.traceEntry);
        }
      }
      break;
    case 'message_end':
      if (p.kind === 'assistant') {
        if (!S.streaming) {
          const node = appendHtml(`<div class="who">rcode</div><div class="md"></div>`, 'msg msg-assistant');
          S.streaming = { el: node, text: '' };
          if (p.model) S.traceModel = p.model;
          const entry = tracePush('assistant', { text: '', model: p.model || '' });
          entry.dom = `trace-${entry.order}`;
          node.id = entry.dom;
          S.streaming.traceEntry = entry;
        }
        const target = streamingMd();
        if (target) { target.innerHTML = md(p.text || S.streaming.text); renderDiagrams(target).catch(() => {}); }
        // One seq for the whole assistant bubble: a `response` or `thinking`
        // hit both come from this message_end event.
        if (S.streaming && S.streaming.el) S.streaming.el.dataset.seq = String(event.seq);
        if (S.streaming.traceEntry) {
          S.streaming.traceEntry.text = p.text || S.streaming.text;
          if (p.model) S.streaming.traceEntry.model = p.model;
          traceEnd(S.streaming.traceEntry);
        }
        S.streaming = null;
        scrollToBottom();
      }
      break;
    case 'thinking_delta': {
      // Reasoning stream — one trajectory row that grows in place, plus a live
      // block in the chat so the thinking is readable where the user is looking.
      if (!S.thinkingEntry) {
        if (p.model) S.traceModel = p.model;
        const entry = tracePush('thinking', { text: '', model: p.model || '' });
        S.thinkingEntry = entry;
      }
      S.thinkingEntry.text = (S.thinkingEntry.text || '') + (p.delta || '');
      refreshTraceRow(S.thinkingEntry);
      showThinking(p.delta || '', p.model || '');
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
      // A `tool_result` hit carries this event's seq, so the card is stamped
      // here (not at tool_start) to keep search jumps aligned with the output.
      if (item.el) item.el.dataset.seq = String(event.seq);
      renderTimeline();
      // Reflect the settled state on the trajectory row; its duration comes
      // from startedAt/endedAt (set by traceEnd), matching the other rows.
      if (item.traceEntry) {
        const entry = tracePush('tool', {
          name: item.name, args: item.args, state: item.state,
          text: item.text, model: item.traceEntry.model || S.traceModel || '',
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
    case 'todo_update':
      showTodos(p);
      break;
    case 'question_request':
      showQuestion(p);
      break;
    case 'question_resolved':
      resolveQuestionCard(p);
      break;
    case 'diff':
      addDiff(event.seq, p.diff || {});
      break;
    case 'compaction': {
      const text = `上下文已压缩：${p.compacted ?? '?'} 条历史 → 1 条摘要（${fmtNum(p.before_tokens)} → ${fmtNum(p.after_tokens)} tokens）`;
      appendNote(text, 'warn');
      // Compaction is a context operation: mirror it onto the trajectory so the
      // timeline pane shows where context was summarized, not just the chat note.
      traceEnd(tracePush('context', { text }));
      if (S.tab === 'context') loadContextStats();
      break;
    }
    case 'memory_recalled': {
      const titles = (p.titles || []).map((t) => `「${t}」`).join('、');
      const text = `触发了 ${Number(p.count) || 0} 条历史记忆：${titles}`;
      appendNote(text);
      traceEnd(tracePush('memory', { text: text + '（已注入本次上下文供参考）' }));
      break;
    }
    case 'memory_saved': {
      const saved = p.saved || [];
      const names = saved.map((m) => `「${m.title || ''}」${m.kind === 'experience' ? '（经验）' : '（坑）'}`).join('、');
      const text = `已保存记忆：${names}`;
      appendNote(text);
      traceEnd(tracePush('memory', { text }));
      break;
    }
    case 'memory_deleted': {
      const text = `已删除记忆 ${p.id || ''}`;
      appendNote(text);
      traceEnd(tracePush('memory', { text }));
      break;
    }
    case 'agent_end':
      endThinking();
      if (S.streaming) {
        const target = streamingMd();
        if (target) { target.innerHTML = md(S.streaming.text); renderDiagrams(target).catch(() => {}); }
        S.streaming = null;
      }
      // The run is over: close any trailing instantaneous step (a final diff /
      // context note) so nothing is left stuck at "进行中".
      traceClose();
      // Explain *why* the run stopped. An error / abort / max_tokens cutoff, or
      // a failed tool followed by a blank reply, otherwise look like a silent
      // interruption. The backend puts this in the persisted event, so the
      // explanation also shows up on replay after a refresh.
      if (p.reason) {
        const kind = p.stop_reason === 'error' || p.stop_reason === 'aborted' ? 'error' : 'warn';
        appendNote(`本次运行结束：${p.reason}`, kind);
      }
      // Fork anchor lives at the END of a completed turn, not on the question
      // bubble: the child inherits this whole turn and the next input is a
      // genuinely new question rather than a repeat of the one above it.
      if (p.message_count != null) {
        const tail = appendHtml(
          `<span class="turn-rule"></span>` +
          `<button class="turn-fork" title="从这一轮的结尾派生新会话">从此分支</button>` +
          `<span class="turn-rule"></span>`,
          'turn-tail');
        const forkBtn = tail.querySelector('.turn-fork');
        if (forkBtn) {
          forkBtn.onclick = (e) => {
            e.stopPropagation();
            const meta = S.sessions.find((s) => s.id === S.currentId);
            if (meta && typeof forkSession === 'function') forkSession(meta, event.seq);
          };
        }
      }
      // A finished run may have added a model turn with real usage, so the
      // stats pane is now stale — refresh it when that tab is showing.
      if (S.tab === 'context') loadContextStats();
      break;
    case 'error':
      endThinking();
      appendNote(p.message || '发生错误', 'error');
      break;
    case 'cancelled':
      endThinking();
      appendNote(p.text || '任务已中断', 'warn');
      setState('idle', '已中断');
      break;
    case 'subagent_started':
      showSubagent(p);
      break;
    case 'subagent_finished':
      finishSubagent(p);
      break;
    // ── ACP takeover ──
    // An external agent took over this session. Its output goes into the
    // timeline as a separate 'acp' lane so it never mixes with the built-in
    // agent's steps, and the handoff note lands as a normal note.
    case 'acp_started': {
      endThinking();
      // A new takeover starts from scratch: the previous round's streaks must
      // not swallow this round's output into its rows.
      breakAcpStreak('all');
      const who = p.title || p.agent || '外部 agent';
      const ver = p.version ? ` ${p.version}` : '';
      const detail = [p.model ? `模型 ${p.model}` : '', p.effort ? `思考 ${p.effort}` : '']
        .filter(Boolean).join(' · ');
      appendNote(`外部 ACP agent「${who}」${ver}${detail ? `（${detail}）` : ''} 已接管本会话，运行过程见右侧「时间线」`, 'info');
      // The ACP profile's model is only carried by `acp_started`; the later
      // acp_* events (message / thought / tool) don't repeat it, so remember it
      // and stamp every ACP lane row with the same model.
      S.traceModel = p.model || '';
      tracePush('acp', { text: `${who} 接管会话`, state: 'live', model: p.model || '', label: 'ACP 接管' }, 'acp-session');
      if (!S.replaying) {
        // ACP output goes to the inspector timeline, not the main transcript.
        // Surface it on live takeover so the session never looks silently stuck.
        if (typeof layout !== 'undefined' && layout.inspFolded) {
          layout.inspFolded = false;
          applyLayout();
          saveLayout();
        }
        switchTab('timeline');
        applyTabVisibility();
      }
      break;
    }
    case 'acp_prompt':
      {
        const imgs = Number(p.image_count) || 0;
        const suffix = imgs > 0 ? `（含 ${imgs} 张图片）` : '';
        tracePush('acp', { text: `${p.text || ''}${suffix}`, state: 'live', model: S.traceModel || '', label: 'ACP 任务' }, `acp-prompt-${++S.acpEventSeq}`);
      }
      break;
    case 'acp_message':
      appendAcpMessage(p.text || '');
      // Chunks stream as many tiny events; a row per chunk floods the timeline
      // (hundreds of fragment rows, O(N^2) head rebuilds) and a single fixed
      // key freezes all text at the FIRST chunk's position, before the tool
      // calls it actually interleaved with. Merge consecutive chunks into one
      // rolling row: a new row starts only after a tool call or another ACP
      // step breaks the streak, so each burst sits at its true event position.
      // A thought chunk is such a break: the reasoning between two text
      // bursts must not pull the second burst back to the first one's row.
      breakAcpStreak('thought');
      if (!S.acpMsgKey) {
        S.acpMsgKey = `acp-message-${++S.acpEventSeq}`;
        S.acpMsgText = '';
      }
      S.acpMsgText += p.text || '';
      tracePush('acp', { text: S.acpMsgText, state: 'live', model: S.traceModel || '', label: 'ACP 助手' }, S.acpMsgKey);
      break;
    case 'acp_thought':
      // Symmetric: a text burst ends the thought streak.
      breakAcpStreak('message');
      if (!S.acpThKey) {
        S.acpThKey = `acp-thought-${++S.acpEventSeq}`;
        S.acpThText = '';
      }
      S.acpThText += p.text || '';
      tracePush('acp', { text: S.acpThText, state: 'live', model: S.traceModel || '', label: 'ACP 思考' }, S.acpThKey);
      break;
    case 'acp_tool_start': {
      // A tool call breaks the current message/thought streak: the next chunk
      // starts a fresh row positioned after this tool. The chat bubble breaks
      // too, so the text the agent writes *after* this tool lands below its
      // card instead of inside the bubble that sits above it.
      breakAcpStreak('all');
      closeAcpBubble();
      const key = `acp-${p.id || ''}`;
      let item = S.toolIndex.get(key);
      if (!item) item = startTool({ id: key, name: p.name || 'ACP 工具', args: p.args || {} });
      if (p.args && Object.keys(p.args).length) item.args = { ...(item.args || {}), ...p.args };
      updateToolCard(item);
      break;
    }
    case 'acp_tool_update': {
      breakAcpStreak('all');
      closeAcpBubble();
      const key = `acp-${p.id || ''}`;
      let item = S.toolIndex.get(key);
      if (!item) item = startTool({ id: key, name: p.name || 'ACP 工具', args: p.args || {} });
      // Later updates often omit the title/input; keep the first known values.
      if (p.name && p.name !== 'ACP 工具') item.name = p.name;
      if (p.args && Object.keys(p.args).length) item.args = { ...(item.args || {}), ...p.args };
      const state = p.status === 'completed' ? 'ok'
        : (p.status === 'failed' || p.status === 'cancelled' ? 'err' : 'run');
      item.state = state;
      if (p.text) item.text = (item.text || '') + p.text;
      updateToolCard(item);
      const entry = tracePush('tool', {
        name: item.name, args: item.args, text: item.text, state, id: p.id || '',
        model: item.traceEntry?.model || S.traceModel || '',
      }, `tool-${key}`);
      if (state !== 'run') traceEnd(entry);
      break;
    }
    case 'acp_usage':
      if (S.tab === 'context') loadContextStats();
      break;
    case 'acp_plan':
      breakAcpStreak('all');
      closeAcpBubble();
      tracePush('acp', { text: `计划：${(p.entries || []).length} 项`, state: 'live', model: S.traceModel || '', label: 'ACP 计划' }, `acp-plan-${++S.acpEventSeq}`);
      break;
    case 'acp_mode':
      breakAcpStreak('all');
      closeAcpBubble();
      tracePush('acp', { text: `模式切换：${p.mode || ''}`, state: 'live', model: S.traceModel || '', label: 'ACP 模式' }, `acp-mode-${++S.acpEventSeq}`);
      break;
    case 'acp_finished': {
      endThinking();
      // The round is over: end the streaks so the next takeover starts with
      // its own rows instead of extending this round's last one.
      breakAcpStreak('all');
      const who = p.title || p.agent || '外部 agent';
      appendNote(`外部 ACP agent「${who}」已完成接管（${p.stop_reason || 'end_turn'}），结果已并入本会话上下文`);
      tracePush('acp', {
        text: p.text || p.handoff || '', state: 'done', model: S.traceModel || '',
        label: 'ACP 结论',
      }, `acp-finished-${++S.acpEventSeq}`);
      break;
    }
    case 'acp_failed':
      endThinking();
      breakAcpStreak('all');
      appendNote(p.message || 'ACP 接管失败', 'error');
      tracePush('acp', { text: p.message || 'ACP 接管失败', state: 'err', model: S.traceModel || '', label: 'ACP 失败' }, `acp-failed-${++S.acpEventSeq}`);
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
    id: item.id, model: S.traceModel || '',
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
  item.el.className = `tool-card ${cls}${open ? ' open' : ''}`;
  // The head is the always-visible part; rebuild it in place so state flips
  // (run → ok / wait / err) stay cheap and idempotent.
  let head = item.el.querySelector('.tool-head');
  if (!head) {
    head = document.createElement('div');
    head.className = 'tool-head';
    item.el.appendChild(head);
  }
  const reason = toolReason(item.args);
  head.innerHTML = `
    <span class="tool-glyph">${glyph(item.name)}</span>
    <span class="tool-name">${esc(item.name)}</span>
    <span class="tool-summary">${esc(argSummary(item.name, item.args))}</span>
    ${reason ? `<span class="tool-reason" title="${esc(reason)}">${esc(reason)}</span>` : ''}
    ${item.state === 'ok' || item.state === 'err' ? `<span class="tool-ms">${fmtMs(item.duration)}</span>` : ''}
    <span class="tool-status ${stateCls}">${stateText}</span>`;
  head.onclick = () => { item.el.classList.toggle('open'); ensureToolBody(item); };
  // The body (args + full output) is hidden unless the card is open. Building it
  // for every historical card during replay mounts hundreds of large text blocks
  // and is the main cause of slow load on long sessions, so it is created lazily
  // on first expand instead. A card that is open (or gets opened) keeps its body
  // in sync so streaming output stays live.
  if (open) refreshToolBody(item);
  else item.el.querySelector('.tool-body')?.remove();
}

/// Rebuild an open card's body so args/output reflect the latest item state.
/// Creates the body on first open; a closed card has no body to refresh.
function refreshToolBody(item) {
  if (!item.el) return;
  const existing = item.el.querySelector('.tool-body');
  if (existing) existing.remove();
  item._pluginEntry = null;
  const pluginHtml = typeof renderToolOutput === 'function' ? renderToolOutput(item) : null;
  const outputHtml = pluginHtml !== null
    ? pluginHtml
    : `<pre>${esc(item.text || '（暂无输出）')}</pre>`;
  const body = document.createElement('div');
  body.className = 'tool-body';
  const reason = toolReason(item.args);
  body.innerHTML = `
    ${reason ? `<div class="tool-label">调用原因</div><div class="tool-reason-line">${esc(reason)}</div>` : ''}
    <div class="tool-label">参数</div>
    <pre>${esc(JSON.stringify(item.args, null, 2))}</pre>
    <div class="tool-label">输出</div>
    ${outputHtml}`;
  item.el.appendChild(body);
  if (typeof mountToolOutput === 'function') mountToolOutput(item);
}

/// Materialize a tool card's expandable body on first expand. Delegates to
/// refreshToolBody, which is a no-op refresh when the body already exists.
function ensureToolBody(item) {
  if (!item.el) return;
  if (item.el.querySelector('.tool-body')) return;
  refreshToolBody(item);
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
    ${p.purpose ? `<div class="approval-purpose">调用原因：${esc(p.purpose)}</div>` : ''}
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

// ── task checklist (todo_write) ───────────────────────────────────────────
// A single persistent card in the transcript, updated in place on every
// todo_update so replay (which emits many updates) ends at the latest state.
// Row markup lives in core.js::todoListHtml so the inspector "任务" pane
// (panels.js) can render the identical checklist from the same S.todos.
function renderTodos() {
  const list = Array.isArray(S.todos) ? S.todos : [];
  if (!list.length) {
    if (S.todoCard && S.todoCard.isConnected) S.todoCard.remove();
    S.todoCard = null;
    return;
  }
  const done = todoDoneCount(list);
  let card = S.todoCard;
  if (!card || !card.isConnected) {
    card = document.createElement('div');
    card.className = 'todo-card';
    card.innerHTML = `
      <div class="todo-head">
        <span class="todo-title">任务清单</span>
        <span class="todo-progress"></span>
      </div>
      <ul class="todo-list"></ul>`;
    S.todoCard = appendNode(card);
  }
  const progress = card.querySelector('.todo-progress');
  if (progress) progress.textContent = `${done}/${list.length}`;
  const ul = card.querySelector('.todo-list');
  if (!ul) return;
  ul.innerHTML = todoListHtml(list);
}

function showTodos(p) {
  S.todos = Array.isArray(p.todos) ? p.todos : [];
  renderTodos();
  renderTodosPane();
}

// ── user questions (ask_user_question) ─────────────────────────────────────
function showQuestion(p) {
  const rid = p.request_id;
  if (!rid || S.questions.has(rid)) return; // idempotent on replay/dup
  const item = S.toolIndex.get(p.tool_call_id);
  if (item && item.state === 'run') {
    item.state = 'wait'; updateToolCard(item); renderTimeline();
    if (item.traceEntry) tracePush('tool', { name: item.name, args: item.args, state: 'wait' }, `tool-${item.id}`);
  }

  const card = document.createElement('div');
  card.className = 'question-card';
  card.dataset.requestId = rid;

  const questions = Array.isArray(p.questions) ? p.questions : [];
  const blocks = questions.map((q, qi) => {
    const id = esc(q.id || `q${qi + 1}`);
    const header = q.header ? `<span class="pill">${esc(q.header)}</span>` : '';
    const multi = !!q.multi_select;
    const options = Array.isArray(q.options) ? q.options : [];
    let optsHtml = '';
    if (options.length) {
      optsHtml = `<div class="qopts" role="${multi ? 'group' : 'radiogroup'}" data-multi="${multi ? '1' : '0'}">` +
        options.map((o, oi) => {
          const label = esc(o.label ?? '');
          const desc = o.description ? `<span class="qopt-desc">${esc(o.description)}</span>` : '';
          return `<button type="button" class="qopt" data-label="${label}" data-index="${oi}" role="${multi ? 'checkbox' : 'radio'}" aria-checked="false">` +
            `<span class="qopt-mark">${multi ? '☐' : '○'}</span>` +
            `<span class="qopt-label">${label}</span>${desc}</button>`;
        }).join('') + `</div>`;
    } else {
      // No options: free-text answer.
      optsHtml = `<input class="qcustom" type="text" placeholder="输入你的回答…" />`;
    }
    const custom = options.length
      ? `<input class="qcustom" type="text" placeholder="其他 / 补充说明（可选）" />`
      : '';
    return `<div class="question-block" data-qid="${id}" data-multi="${multi ? '1' : '0'}">
      <div class="question-head">${multi ? '☑' : '❓'} ${esc(q.question || '')}${header}</div>
      ${optsHtml}
      ${custom}
    </div>`;
  }).join('');

  card.innerHTML = `
    <div class="question-title">&#10067; Agent 想向你确认
      <span class="pill">${questions.length} 个问题</span></div>
    <div class="question-body">${blocks}</div>
    <div class="question-actions">
      <button class="btn small primary" data-qsubmit="1">提交答案</button>
      <span class="hint">可多选后一次提交 · 也可只填写补充说明</span>
    </div>`;

  if (S.replaying) {
    const actions = card.querySelector('.question-actions');
    if (actions) actions.innerHTML = '<span class="hint">历史提问 · 仅回放</span>';
    card.querySelectorAll('.qopt, .qcustom').forEach((el) => { el.disabled = true; });
  } else {
    // Option toggle: radio toggles within its group, checkbox toggles freely.
    card.querySelectorAll('.qopts').forEach((group) => {
      const multi = group.dataset.multi === '1';
      group.querySelectorAll('.qopt').forEach((opt) => {
        opt.onclick = () => {
          if (opt.disabled || card.dataset.resolved === '1') return;
          if (!multi) {
            group.querySelectorAll('.qopt').forEach((o) => {
              o.classList.remove('selected');
              o.setAttribute('aria-checked', 'false');
              o.querySelector('.qopt-mark').textContent = '○';
            });
          }
          const on = !opt.classList.contains('selected');
          opt.classList.toggle('selected', on);
          opt.setAttribute('aria-checked', on ? 'true' : 'false');
          opt.querySelector('.qopt-mark').textContent = multi ? (on ? '☑' : '☐') : (on ? '●' : '○');
        };
      });
    });
    const submit = card.querySelector('button[data-qsubmit]');
    if (submit) submit.onclick = async () => {
      submit.disabled = true;
      const answers = [];
      card.querySelectorAll('.question-block').forEach((block) => {
        const qid = block.dataset.qid;
        const selected = Array.from(block.querySelectorAll('.qopt.selected')).map((o) => o.dataset.label);
        const customEl = block.querySelector('.qcustom');
        const custom = customEl ? customEl.value.trim() : '';
        const ans = { id: qid, selected };
        if (custom) ans.custom = custom;
        answers.push(ans);
      });
      try {
        const res = await api(`/api/sessions/${encodeURIComponent(S.currentId)}/answer`, {
          method: 'POST', body: JSON.stringify({ request_id: rid, answers }),
        });
        if (card.dataset.resolved !== '1') {
          const actions = card.querySelector('.question-actions');
          if (actions) actions.innerHTML = `<span class="hint">${
            res && res.ok === false ? '该提问已处理' : '已提交，等待 Agent 继续…'
          }</span>`;
        }
      } catch (err) {
        appendNote(`提交回答失败：${err.message}`, 'error');
        submit.disabled = false;
      }
    };
  }

  S.questions.set(rid, card);
  appendNode(card);
}

function resolveQuestionCard(p) {
  const card = S.questions.get(p.request_id);
  if (card) {
    card.dataset.resolved = '1';
    card.style.opacity = '.72';
    card.querySelectorAll('.qopt, .qcustom').forEach((el) => { el.disabled = true; });
    const title = card.querySelector('.question-title');
    if (title) {
      const answers = Array.isArray(p.answers) ? p.answers : [];
      const summary = answers.map((a) => {
        const chosen = Array.isArray(a.selected) && a.selected.length ? a.selected.join('、') : (a.custom || '未选择');
        return `${a.id || '?'}: ${chosen}`;
      }).join('；');
      title.innerHTML = `✓ 已回答 <span class="pill">${esc(p.reason || '')}</span>`;
      const body = card.querySelector('.question-body');
      if (body && summary) body.innerHTML = `<div class="question-answer">${esc(summary)}</div>`;
    }
    const actions = card.querySelector('.question-actions');
    if (actions) actions.innerHTML = '';
    S.questions.delete(p.request_id);
  }
  const item = S.toolIndex.get(p.tool_call_id);
  if (item && item.state === 'wait') {
    item.state = 'run'; updateToolCard(item); renderTimeline();
    if (item.traceEntry) tracePush('tool', { name: item.name, args: item.args, state: 'run' }, `tool-${item.id}`);
  }
}

// ── sub agents ─────────────────────────────────────────────────────────────
// A delegated sub-task runs in its own session (replayable there). The parent
// transcript only shows a summary card with a link to that session.
function showSubagent(p) {
  const card = appendHtml(
    `<div class="subagent-head">` +
      `<span class="subagent-glyph">&#9670;</span>` +
      `<span class="subagent-name">子 agent · ${esc(p.name || '')}</span>` +
      `<span class="subagent-state">运行中…</span>` +
    `</div>` +
    `<div class="subagent-task">${esc(p.task || '')}</div>` +
    `<div class="subagent-summary"></div>` +
    `<button class="subagent-open" hidden>打开子会话</button>`,
    'subagent-card');
  S.subagents.set(p.run_id || '', card);
}

function finishSubagent(p) {
  const card = S.subagents.get(p.run_id);
  if (!card) return;
  const state = card.querySelector('.subagent-state');
  if (state) state.textContent = p.ok ? '完成' : (p.reason || '未完成');
  card.classList.toggle('failed', !p.ok);
  const summary = card.querySelector('.subagent-summary');
  if (summary) summary.textContent = p.summary || '';
  const open = card.querySelector('.subagent-open');
  if (open && p.session_id) {
    open.hidden = false;
    open.onclick = () => {
      if (typeof selectSession === 'function') selectSession(p.session_id);
    };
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
