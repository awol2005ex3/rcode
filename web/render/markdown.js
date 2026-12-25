'use strict';

/* markdown — zero-dependency Markdown renderer (HTML-escaped by default)
   plus lazy mermaid diagram glue. Every dynamic text passes through esc();
   never bypass md() with raw innerHTML. */

// Block-level dispatcher, checked in this order: fence → hr → heading → quote
// → table → list → paragraph. The order matters: a table separator line also
// looks like a horizontal rule, and a list marker line also looks like text.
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
      else out.push(`<div class="code-block"><div class="code-head"><span class="code-lang">${esc(lang || 'text')}</span><button class="code-copy" type="button" title="复制代码">复制</button></div><pre class="code"><code>${esc(code)}</code></pre></div>`);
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
      // Export button lives inside the wrapper so delegated clicks (app.js)
      // can always reach the matching <table>, even though streaming re-renders.
      let t = '<div class="md-table-wrap"><button class="md-export" type="button" title="导出为 Excel（.xlsx）">📊 导出 Excel</button><table><thead><tr>';
      header.forEach((c, idx) => { t += `<th${aligns[idx] ? ` style="text-align:${aligns[idx]}"` : ''}>${inline(c.trim())}</th>`; });
      t += '</tr></thead><tbody>';
      rows.forEach((r) => {
        t += '<tr>';
        header.forEach((_, idx) => { t += `<td${aligns[idx] ? ` style="text-align:${aligns[idx]}"` : ''}>${inline((r[idx] || '').trim())}</td>`; });
        t += '</tr>';
      });
      t += '</tbody></table></div>';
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

// Split a table row on unescaped `|` (a `\|` inside a cell is content, not a
// delimiter) and drop the optional leading/trailing pipes.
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

// Indent-based membership test: a line belongs to the list whose base indent is
// no deeper than its own. Used by the dispatcher and while scanning children.
const isListItemLine = (l, base) => {
  const m = l.match(/^(\s*)([-*+]|\d+[.)])\s+/);
  return m ? m[1].length >= (base == null ? 0 : base) : false;
};

// Recursive list parser. Deeper-indented lines recurse into a child list; a
// marker-type switch at the same depth starts a new list instead of merging, so
// `1.` and `-` siblings render as two lists, matching CommonMark.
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

// GFM task item (`[ ]` / `[x]`). The checkbox is disabled because the
// transcript is read-only.
function renderListItem(content) {
  const task = content.match(/^\[([ xX])\]\s+(.*)$/);
  if (task) {
    return `<label class="task"><input type="checkbox" disabled${task[1].toLowerCase() === 'x' ? ' checked' : ''}> ${inline(task[2])}</label>`;
  }
  return inline(content);
}

// Inline-level markdown. Anything not recognised as a marker lands in `buf`
// and is escaped by flush(), so raw HTML in the source can never reach the DOM;
// nested spans recurse back through inline().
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
        window.mermaid.initialize(mermaidConfig(currentTheme()));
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

// ── markdown table → Excel (.xlsx) export ──────────────────────────────────
// Zero-dependency port of the exportHtmlTableToExcel flow: read cell text off
// the rendered DOM table, pack minimal SpreadsheetML parts into a STORE-mode
// zip, download as .xlsx. Header row gets bold + light fill + wrapped text;
// column widths fit content (CJK counts double); numeric-looking cells are
// stored as numbers so they stay sortable / formula-friendly in Excel.

function collectMdTable(tableEl) {
  const rows = [];
  tableEl.querySelectorAll('tr').forEach((tr) => {
    const row = [];
    tr.querySelectorAll('th, td').forEach((cell) => {
      const text = (cell.textContent || '').replace(/\s+/g, ' ').trim();
      // Only plain, comma-free numbers become numeric cells; "1,958" / "+91.41%" / "163.81万" stay text.
      const num = /^-?\d+(\.\d+)?$/.test(text) ? Number(text) : NaN;
      row.push(Number.isFinite(num) ? num : text);
    });
    if (row.length) rows.push(row);
  });
  return rows;
}

function crc32(u8) {
  if (!crc32.TABLE) {
    crc32.TABLE = new Uint32Array(256);
    for (let n = 0; n < 256; n++) {
      let c = n;
      for (let k = 0; k < 8; k++) c = (c & 1) ? (0xEDB88320 ^ (c >>> 1)) : (c >>> 1);
      crc32.TABLE[n] = c >>> 0;
    }
  }
  let c = 0xFFFFFFFF;
  for (let i = 0; i < u8.length; i++) c = crc32.TABLE[(c ^ u8[i]) & 0xFF] ^ (c >>> 8);
  return (c ^ 0xFFFFFFFF) >>> 0;
}

// Minimal zip writer (no compression): local headers + data + central
// directory + EOCD. Sufficient for a small text-based xlsx package.
function zipStore(files) {
  const enc = new TextEncoder();
  const now = new Date();
  const dosTime = (now.getHours() << 11) | (now.getMinutes() << 5) | (now.getSeconds() >> 1);
  const dosDate = (((now.getFullYear() - 1980) & 0x7f) << 9) | ((now.getMonth() + 1) << 5) | now.getDate();
  const u16 = (v) => [v & 0xFF, (v >>> 8) & 0xFF];
  const u32 = (v) => [v & 0xFF, (v >>> 8) & 0xFF, (v >>> 16) & 0xFF, (v >>> 24) & 0xFF];
  const chunks = [];
  const central = [];
  let offset = 0;
  for (const f of files) {
    const name = enc.encode(f.name);
    const data = f.data;
    const crc = crc32(data);
    const local = new Uint8Array([
      ...u32(0x04034b50), ...u16(20), ...u16(0x0800), ...u16(0),
      ...u16(dosTime), ...u16(dosDate), ...u32(crc),
      ...u32(data.length), ...u32(data.length), ...u16(name.length), ...u16(0),
    ]);
    chunks.push(local, name, data);
    central.push(new Uint8Array([
      ...u32(0x02014b50), ...u16(20), ...u16(20), ...u16(0x0800), ...u16(0),
      ...u16(dosTime), ...u16(dosDate), ...u32(crc),
      ...u32(data.length), ...u32(data.length), ...u16(name.length),
      ...u16(0), ...u16(0), ...u16(0), ...u16(0), ...u32(0), ...u32(offset),
    ]), name);
    offset += local.length + name.length + data.length;
  }
  const cdStart = offset;
  let cdSize = 0;
  for (const c of central) cdSize += c.length;
  const eocd = new Uint8Array([
    ...u32(0x06054b50), ...u16(0), ...u16(0),
    ...u16(files.length), ...u16(files.length),
    ...u32(cdSize), ...u32(cdStart), ...u16(0),
  ]);
  const out = new Uint8Array(cdStart + cdSize + eocd.length);
  let p = 0;
  for (const c of chunks.concat(central, [eocd])) { out.set(c, p); p += c.length; }
  return out;
}

function buildXlsxBlob(rows) {
  const enc = new TextEncoder();
  const HEAD = '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>';
  const escXml = (s) => String(s)
    .replace(/[\u0000-\u0008\u000b\u000c\u000e-\u001f]/g, '')
    .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;').replace(/'/g, '&apos;');
  const colRef = (n) => {
    let s = '';
    while (n > 0) { const r = (n - 1) % 26; s = String.fromCharCode(65 + r) + s; n = Math.floor((n - 1) / 26); }
    return s;
  };
  const colCount = Math.max(...rows.map((r) => r.length));

  // Column width fit: longest display width + 2, clamped to [10, 50] (same
  // bounds as the reference); CJK chars count double to match real rendering.
  const widths = [];
  for (let c = 0; c < colCount; c++) {
    let w = 0;
    for (const r of rows) {
      const text = typeof r[c] === 'number' ? String(r[c]) : String(r[c] || '');
      let len = 0;
      for (const ch of text) len += ch.charCodeAt(0) > 255 ? 2 : 1;
      if (len > w) w = len;
    }
    widths.push(Math.min(Math.max(w + 2, 10), 50));
  }
  const colsXml = widths.map((w, i) => `<col min="${i + 1}" max="${i + 1}" width="${w}" customWidth="1"/>`).join('');

  // Style 1 = header (bold + F3F4F6 fill, wrapped), style 2 = data cell.
  let sheetData = '';
  rows.forEach((row, ri) => {
    const s = ri === 0 ? 1 : 2;
    let cells = '';
    for (let ci = 0; ci < colCount; ci++) {
      const ref = `${colRef(ci + 1)}${ri + 1}`;
      const v = row[ci];
      if (typeof v === 'number') cells += `<c r="${ref}" s="${s}"><v>${v}</v></c>`;
      else if (v === '' || v == null) cells += `<c r="${ref}" s="${s}"/>`;
      else cells += `<c r="${ref}" s="${s}" t="inlineStr"><is><t xml:space="preserve">${escXml(v)}</t></is></c>`;
    }
    sheetData += `<row r="${ri + 1}">${cells}</row>`;
  });

  const sheet = `${HEAD}<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cols>${colsXml}</cols><sheetData>${sheetData}</sheetData></worksheet>`;
  const styles = `${HEAD}<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">`
    + '<fonts count="2"><font><sz val="11"/><name val="Calibri"/></font><font><b/><sz val="11"/><name val="Calibri"/></font></fonts>'
    + '<fills count="3"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill>'
    + '<fill><patternFill patternType="solid"><fgColor rgb="FFF3F4F6"/><bgColor indexed="64"/></patternFill></fill></fills>'
    + '<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>'
    + '<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>'
    + '<cellXfs count="3">'
    + '<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>'
    + '<xf numFmtId="0" fontId="1" fillId="2" borderId="0" xfId="0" applyFont="1" applyFill="1" applyAlignment="1"><alignment vertical="center" wrapText="1"/></xf>'
    + '<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" applyAlignment="1"><alignment vertical="center" wrapText="1"/></xf>'
    + '</cellXfs></styleSheet>';
  const workbook = `${HEAD}<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>`;
  const wbRels = `${HEAD}<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">`
    + '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>'
    + '<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>'
    + '</Relationships>';
  const contentTypes = `${HEAD}<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">`
    + '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
    + '<Default Extension="xml" ContentType="application/xml"/>'
    + '<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>'
    + '<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>'
    + '<Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>'
    + '</Types>';
  const rootRels = `${HEAD}<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">`
    + '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>'
    + '</Relationships>';

  const zip = zipStore([
    { name: '[Content_Types].xml', data: enc.encode(contentTypes) },
    { name: '_rels/.rels', data: enc.encode(rootRels) },
    { name: 'xl/workbook.xml', data: enc.encode(workbook) },
    { name: 'xl/_rels/workbook.xml.rels', data: enc.encode(wbRels) },
    { name: 'xl/styles.xml', data: enc.encode(styles) },
    { name: 'xl/worksheets/sheet1.xml', data: enc.encode(sheet) },
  ]);
  return new Blob([zip], { type: 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet' });
}

function safeFileStem(s) {
  return String(s || '').replace(/[\\/:*?"<>|]/g, ' ').replace(/\s+/g, ' ').trim().slice(0, 24) || '表格';
}

function exportMdTable(tableEl) {
  try {
    const rows = collectMdTable(tableEl);
    if (!rows.length) return false;
    const blob = buildXlsxBlob(rows);
    const meta = S.sessions.find((s) => s.id === S.currentId);
    const now = new Date();
    const pad = (n) => String(n).padStart(2, '0');
    const stamp = `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`;
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `表格_${safeFileStem(meta && meta.title)}_${stamp}.xlsx`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 4000);
    return true;
  } catch (err) {
    appendNote(`导出 Excel 失败：${err && err.message ? err.message : err}`, 'error');
    return false;
  }
}
