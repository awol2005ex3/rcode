'use strict';

/* search — full-text search over session history, in the sidebar.

   Two answers per query: every match inside the *current* session (find in
   page, `/api/sessions/{id}/search`) and the best match in each *other*
   session of every visible workspace (`/api/search/sessions`). A row carries
   the server's excerpt segments, so highlighting is the server's folded
   substring verdict, not a client-side regex guess. Clicking a row opens that
   session (if needed) and scrolls to the matched event.

   The index is a derivation of the append-only `events` table (see
   src/storage/search.rs); this file only reads it. */

const SEARCH_DEBOUNCE_MS = 220;
const SEARCH_LIMIT_OTHER = 20;
const SEARCH_LIMIT_SELF = 40;

let searchTimer = 0;
// Monotonic id so a slow answer for an older query never overwrites a newer one.
let searchToken = 0;

function bindSessionSearch() {
  const input = $('#session-search');
  if (!input) return;
  input.oninput = () => {
    clearTimeout(searchTimer);
    const text = input.value.trim();
    if (!text) {
      renderSearchResults(null);
      return;
    }
    searchTimer = setTimeout(() => runSessionSearch(text), SEARCH_DEBOUNCE_MS);
  };
  input.onkeydown = (e) => {
    e.stopPropagation();
    if (e.key === 'Escape') {
      input.value = '';
      renderSearchResults(null);
      input.blur();
    } else if (e.key === 'Enter') {
      e.preventDefault();
      runSessionSearch(input.value.trim());
    }
  };
}

async function runSessionSearch(text) {
  if (!text) {
    renderSearchResults(null);
    return;
  }
  const token = ++searchToken;
  const own = S.currentId
    ? api(`/api/sessions/${encodeURIComponent(S.currentId)}/search?q=${encodeURIComponent(text)}&limit=${SEARCH_LIMIT_SELF}`).catch(() => null)
    : Promise.resolve(null);
  const others = api(
    `/api/search/sessions?q=${encodeURIComponent(text)}`
      + `&limit=${SEARCH_LIMIT_OTHER}`
      + (S.currentId ? `&exclude=${encodeURIComponent(S.currentId)}` : ''),
  ).catch((err) => {
    if (token === searchToken) appendNote(`会话搜索失败：${err.message}`, 'error');
    return null;
  });
  const [self, rest] = await Promise.all([own, others]);
  if (token !== searchToken) return; // a newer query already answered
  renderSearchResults({
    query: text,
    self: self && self.items ? self.items : [],
    others: rest && rest.items ? rest.items : [],
    complete: !rest || rest.complete !== false,
  });
}

// Segments arrive pre-split by the server (`{ text, hit }`), which keeps the
// highlight aligned on astral code points instead of re-finding terms here.
function searchSnippet(segments) {
  return (segments || [])
    .map((seg) => (seg.hit ? `<mark>${esc(seg.text)}</mark>` : esc(seg.text)))
    .join('');
}

const FIELD_LABELS = {
  title: '标题',
  prompt: '提问',
  response: '回答',
  thinking: '思考',
  tool_call: '工具调用',
  tool_result: '工具输出',
};

function searchRowHtml(hit) {
  const label = FIELD_LABELS[hit.field] || hit.field;
  return `
    <div class="search-row" data-session="${esc(hit.session_id)}" data-seq="${Number(hit.seq) || 0}">
      <div class="sr-head">
        <span class="sr-title">${esc(hit.title)}</span>
        <span class="sr-field">${esc(label)}</span>
      </div>
      <div class="sr-snippet">${searchSnippet(hit.segments)}</div>
    </div>`;
}

function renderSearchResults(payload) {
  const box = $('#search-results');
  const list = $('#session-list');
  if (!box || !list) return;
  if (!payload) {
    box.classList.add('hidden');
    box.innerHTML = '';
    return;
  }
  const total = payload.self.length + payload.others.length;
  let html = `<div class="sr-count">${total ? `${total} 处匹配` : `没有匹配「${esc(payload.query)}」的内容`}</div>`;
  if (payload.self.length) {
    html += `<div class="sr-group">本会话</div>${payload.self.map(searchRowHtml).join('')}`;
  }
  if (payload.others.length) {
    html += `<div class="sr-group">其他会话</div>${payload.others.map(searchRowHtml).join('')}`;
  }
  if (!payload.complete) {
    html += '<div class="sr-note">索引尚未覆盖全部历史，结果来自已索引部分</div>';
  }
  box.innerHTML = html;
  box.classList.remove('hidden');
  box.querySelectorAll('.search-row').forEach((row) => {
    row.onclick = () => jumpToSearchHit(row.dataset.session, Number(row.dataset.seq) || 0);
  });
}

// Jump: same session scrolls the transcript, another session is opened first
// and scrolled once its replay finishes (see transcript.js `replay_end`).
function jumpToSearchHit(sessionId, seq) {
  if (!sessionId) return;
  if (sessionId === S.currentId) {
    revealSearchHit(seq);
    return;
  }
  S.pendingJump = { sessionId, seq };
  selectSession(sessionId);
}

function revealSearchHit(seq) {
  const scroller = $('#transcript');
  if (!scroller) return;
  const node = seq > 0 ? scroller.querySelector(`[data-seq="${seq}"]`) : null;
  if (!node) {
    // A title match (seq 0) or a message the replay has not drawn yet.
    scroller.scrollTo({ top: 0, behavior: 'smooth' });
    return;
  }
  node.scrollIntoView({ block: 'center', behavior: 'smooth' });
  node.classList.add('search-hit');
  setTimeout(() => node.classList.remove('search-hit'), 2400);
}
