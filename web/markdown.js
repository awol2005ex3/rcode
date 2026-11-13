'use strict';

/* markdown — zero-dependency Markdown renderer (HTML-escaped by default)
   plus lazy mermaid diagram glue. Every dynamic text passes through esc();
   never bypass md() with raw innerHTML. */

function md(source) {
  const text = String(source ?? '').replace(/\r\n?/g, '\n');
  const lines = text.split('\n');
  const out = [];
  let i = 0;
  const N = lines.length;

  const isFence = (l) => l.match(/^(\s*)(`{3,}|~{3,})\s*([^\s`~]*)\s*$/);
  const isHr = (l) => /^([-*_])(\s*\1){2,}\s*$/.test(l.trim());
  const isHeading = (l) => /^#{1,6}\s+/.test(l);
  const isQuote = (l) => /^>\s?/.test(l);
  const isTableSep = (l) => l.includes('-') && /^\s*\|?[\s:|-]+\|?\s*$/.test(l);

  while (i < N) {
    const line = lines[i];
    if (line.trim() === '') { i++; continue; }

    const fence = isFence(line);
    if (fence) {
      const marker = fence[2][0];
      const minLen = fence[2].length;
      const lang = (fence[3] || '').toLowerCase();
      i++;
      const buf = [];
      while (i < N) {
        const close = isFence(lines[i]);
        if (close && close[2][0] === marker && close[2].length >= minLen) break;
        buf.push(lines[i]);
        i++;
      }
      i++; // consume closing fence
      const code = buf.join('\n');
      if (lang === 'mermaid') out.push(mermaidBlock(code));
      else out.push(`<pre class="code"><div class="code-lang">${esc(lang || 'text')}</div><code>${esc(code)}</code></pre>`);
      continue;
    }

    if (isHr(line)) { out.push('<hr>'); i++; continue; }
    if (isHeading(line)) {
      const m = line.match(/^(#{1,6})\s+(.*)$/);
      out.push(`<h${m[1].length}>${inline(m[2].trim())}</h${m[1].length}>`);
      i++; continue;
    }
    if (isQuote(line)) {
      const buf = [];
      while (i < N && isQuote(lines[i])) { buf.push(lines[i].replace(/^>\s?/, '')); i++; }
      out.push(`<blockquote>${md(buf.join('\n'))}</blockquote>`);
      continue;
    }
    if (line.includes('|') && i + 1 < N && isTableSep(lines[i + 1])) {
      const header = splitRow(line);
      const aligns = splitRow(lines[i + 1]).map((c) => {
        const t = c.trim();
        const l = t.startsWith(':'), r = t.endsWith(':');
        return l && r ? 'center' : r ? 'right' : l ? 'left' : '';
      });
      i += 2;
      const rows = [];
      while (i < N && lines[i].includes('|') && lines[i].trim() !== '' && !isHr(lines[i])) {
        rows.push(splitRow(lines[i])); i++;
      }
      let t = '<table><thead><tr>';
      header.forEach((c, idx) => { t += `<th${aligns[idx] ? ` style="text-align:${aligns[idx]}"` : ''}>${inline(c.trim())}</th>`; });
      t += '</tr></thead><tbody>';
      rows.forEach((r) => {
        t += '<tr>';
        header.forEach((_, idx) => { t += `<td${aligns[idx] ? ` style="text-align:${aligns[idx]}"` : ''}>${inline((r[idx] || '').trim())}</td>`; });
        t += '</tr>';
      });
      t += '</tbody></table>';
      out.push(t);
      continue;
    }
    if (isListItemLine(line, 0)) {
      const res = parseList(lines, i, 0);
      out.push(res.html);
      i = res.next;
      continue;
    }

    // paragraph
    const para = [];
    while (i < N && lines[i].trim() !== '' &&
           !isFence(lines[i]) && !isHr(lines[i]) && !isHeading(lines[i]) &&
           !isQuote(lines[i]) && !isListItemLine(lines[i], 0) &&
           !(lines[i].includes('|') && i + 1 < N && isTableSep(lines[i + 1]))) {
      para.push(lines[i]); i++;
    }
    out.push(`<p>${inline(para.join('\n'))}</p>`);
  }
  return out.join('\n');
}

function splitRow(line) {
  let s = line.trim();
  if (s.startsWith('|')) s = s.slice(1);
  if (s.endsWith('|')) s = s.slice(0, -1);
  const out = []; let cur = ''; let esc = false;
  for (const ch of s) {
    if (esc) { cur += ch; esc = false; continue; }
    if (ch === '\\') { esc = true; continue; }
    if (ch === '|') { out.push(cur); cur = ''; continue; }
    cur += ch;
  }
  out.push(cur);
  return out;
}

function isWord(ch) { return ch != null && /[A-Za-z0-9]/.test(ch); }

const isListItemLine = (l, base) => {
  const m = l.match(/^(\s*)([-*+]|\d+[.)])\s+/);
  return m ? m[1].length >= (base == null ? 0 : base) : false;
};

function parseList(lines, i, base) {
  const ordered = /^\s*\d+[.)]\s+/.test(lines[i]);
  const items = [];
  let cur = null;
  const N = lines.length;
  while (i < N) {
    const line = lines[i];
    if (line.trim() === '') {
      let j = i + 1;
      while (j < N && lines[j].trim() === '') j++;
      if (j < N && isListItemLine(lines[j], base)) { i = j; continue; }
      break;
    }
    const m = line.match(/^(\s*)([-*+]|\d+[.)])\s+(.*)$/);
    if (!m) break;
    const indent = m[1].length;
    if (indent < base) break;
    if (indent > base) {
      if (cur) { const sub = parseList(lines, i, indent); cur.children.push(sub.html); i = sub.next; }
      else i++;
      continue;
    }
    const itemOrdered = /^\s*\d+[.)]\s+/.test(lines[i]);
    if (itemOrdered !== ordered) break; // marker type switched at same level -> start a new list
    cur = { html: renderListItem(m[3]), children: [] };
    items.push(cur);
    i++;
  }
  let html = ordered ? '<ol>' : '<ul>';
  for (const it of items) {
    html += `<li>${it.html}`;
    if (it.children.length) html += it.children.join('');
    html += '</li>';
  }
  html += ordered ? '</ol>' : '</ul>';
  return { html, next: i };
}

function renderListItem(content) {
  const task = content.match(/^\[([ xX])\]\s+(.*)$/);
  if (task) {
    return `<label class="task"><input type="checkbox" disabled${task[1].toLowerCase() === 'x' ? ' checked' : ''}> ${inline(task[2])}</label>`;
  }
  return inline(content);
}

// inline-level markdown: escapes everything, emits only the tags we generate.
function inline(text) {
  let out = '';
  let buf = '';
  const n = text.length;
  let i = 0;
  const flush = () => { out += esc(buf).replace(/\n/g, '<br>'); buf = ''; };
  while (i < n) {
    const c = text[i];
    if (c === '`') {
      const end = text.indexOf('`', i + 1);
      if (end !== -1) { flush(); out += `<code class="inline">${esc(text.slice(i + 1, end))}</code>`; i = end + 1; continue; }
    }
    if (c === '!' && text[i + 1] === '[') {
      const m = matchLink(text, i + 1);
      if (m) { flush(); out += `<img src="${esc(sanitizeUrl(m.url))}" alt="${esc(m.text)}">`; i = m.end; continue; }
    }
    if (c === '[') {
      const m = matchLink(text, i);
      if (m) { flush(); out += `<a href="${esc(sanitizeUrl(m.url))}" target="_blank" rel="noopener noreferrer">${inline(m.text)}</a>`; i = m.end; continue; }
    }
    if ((c === '*' && text[i + 1] === '*') || (c === '_' && text[i + 1] === '_')) {
      const marker = c + c;
      const end = text.indexOf(marker, i + 2);
      if (end !== -1 && end > i + 1) { flush(); out += `<strong>${inline(text.slice(i + 2, end))}</strong>`; i = end + 2; continue; }
    }
    if ((c === '*' || c === '_') && !isWord(text[i - 1])) {
      const end = text.indexOf(c, i + 1);
      if (end !== -1 && end > i + 1 && !isWord(text[end + 1]) && text[end - 1] !== '\\') {
        flush(); out += `<em>${inline(text.slice(i + 1, end))}</em>`; i = end + 1; continue;
      }
    }
    if (c === '~' && text[i + 1] === '~') {
      const end = text.indexOf('~~', i + 2);
      if (end !== -1) { flush(); out += `<del>${inline(text.slice(i + 2, end))}</del>`; i = end + 2; continue; }
    }
    if (c === '\\' && i + 1 < n) { buf += text[i + 1]; i += 2; continue; }
    buf += c;
    i++;
  }
  flush();
  return out;
}

function matchLink(text, i) {
  if (text[i] !== '[') return null;
  let depth = 0, k = i + 1;
  while (k < text.length) {
    const ch = text[k];
    if (ch === '\\') { k += 2; continue; }
    if (ch === '[') depth++;
    else if (ch === ']') { if (depth === 0) break; depth--; }
    k++;
  }
  if (k >= text.length || text[k] !== ']') return null;
  const linkText = text.slice(i + 1, k);
  let p = k + 1;
  if (text[p] !== '(') return null;
  let r = p + 1, url = '';
  if (text[r] === '<') {
    const end = text.indexOf('>', r);
    if (end === -1) return null;
    url = text.slice(r + 1, end);
    r = end + 1;
  } else {
    while (r < text.length && text[r] !== ')') {
      if (text[r] === '\\' && text[r + 1]) { url += text[r + 1]; r += 2; continue; }
      url += text[r]; r++;
    }
  }
  if (text[r] !== ')') return null;
  return { text: linkText, url: url.trim(), end: r + 1 };
}

function sanitizeUrl(url) {
  const u = String(url).trim();
  if (/^(https?:|mailto:|tel:)/i.test(u)) return u;
  if (/^data:image\//i.test(u)) return u;
  if (/^[\/#.]/.test(u)) return u;
  if (/^[a-z][a-z0-9+.-]*:/i.test(u)) return '#'; // unknown scheme (e.g. javascript:) -> drop
  return u;
}

let mermaidSeq = 0;
function mermaidBlock(code) {
  const id = 'mmd-' + (++mermaidSeq);
  return `<div class="mermaid-block"><pre class="mermaid-src" hidden>${esc(code)}</pre><div class="mermaid-render" data-rid="${id}"></div></div>`;
}

let mermaidPromise = null;
function ensureMermaid() {
  if (window.mermaid) return Promise.resolve(window.mermaid);
  if (mermaidPromise) return mermaidPromise;
  mermaidPromise = new Promise((resolve, reject) => {
    const s = document.createElement('script');
    s.src = '/vendor/mermaid.min.js';
    s.onload = () => {
      try {
        window.mermaid.initialize({ startOnLoad: false, securityLevel: 'strict', theme: 'dark' });
        resolve(window.mermaid);
      } catch (e) { reject(e); }
    };
    s.onerror = () => reject(new Error('mermaid 脚本加载失败'));
    document.head.appendChild(s);
  });
  return mermaidPromise;
}

async function renderDiagrams(root) {
  const scope = root || document;
  const nodes = scope.querySelectorAll('.mermaid-render');
  for (const node of nodes) {
    if (node.dataset.done) continue;
    const src = node.previousElementSibling;
    if (!src || !src.classList.contains('mermaid-src')) { node.dataset.done = '1'; continue; }
    const code = src.textContent;
    node.dataset.done = '1';
    try {
      const mermaid = await ensureMermaid();
      const id = 'mmd-svg-' + Math.random().toString(36).slice(2);
      const { svg } = await mermaid.render(id, code);
      node.innerHTML = svg;
    } catch (e) {
      node.innerHTML = `<pre class="mermaid-error">⚠ 图表渲染失败：${esc(e && e.message ? e.message : e)}\n\n${esc(code)}</pre>`;
    }
  }
}
