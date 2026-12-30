// tinyasr Web Worker (single-thread WASM build, GPL-3.0-or-later)
// Exchanges 16 kHz mono Float32 PCM for JSON recognition events (commit / partial).
let x = null, MEM = null, M = 0, S = 0, vad = null;
const dec = new TextDecoder();
const enc = new TextEncoder();

function str(p) {
  if (!p) return '';
  const m = new Uint8Array(MEM.buffer);
  let e = p;
  while (m[e]) e++;
  return dec.decode(m.subarray(p, e));
}
function put(b) {
  const p = x.tinyasr_alloc(b.length);
  new Uint8Array(MEM.buffer).set(b, p);
  return [p, b.length];
}
function free([p, n]) { x.tinyasr_dealloc(p, n); }
function cstr(s) { return put(enc.encode(s + '\0')); }
function withPcm(a, f) {
  const p = x.tinyasr_alloc(a.length * 4);
  new Float32Array(MEM.buffer, p, a.length).set(a);
  try { return f(p); } finally { x.tinyasr_dealloc(p, a.length * 4); }
}
function parseEvents(p) { return p ? JSON.parse(str(p)) : []; }
function stop() {
  if (!S) return [];
  const ev = parseEvents(x.tinyasr_session_finish(S));
  x.tinyasr_session_free(S);
  S = 0;
  return ev;
}

onmessage = async ev => {
  const m = ev.data;
  try {
    if (m.type === 'init') {
      const now = () => performance.now() / 1000;
      const ex = new WebAssembly.Instance(new WebAssembly.Module(m.wasm), { env: { now } }).exports;
      x = ex;
      MEM = ex.memory;
      postMessage({ type: 'ready' });
    } else if (m.type === 'model') {
      vad = new Uint8Array(m.vad);
      const a = put(new Uint8Array(m.asr)), v = put(vad), err = x.tinyasr_alloc(256);
      const model = x.tinyasr_load(a[0], a[1], v[0], v[1], err, 256);
      const e = str(err);
      free(a); free(v); x.tinyasr_dealloc(err, 256);
      if (!model) throw new Error(e || 'tinyasr_load failed');
      M = model;
      postMessage({ type: 'loaded' });
    } else if (m.type === 'start') {
      stop();
      const l = cstr(m.lang || 'zh-Hans'), err = x.tinyasr_alloc(512);
      new Uint8Array(MEM.buffer)[err] = 0;
      S = x.tinyasr_session_new(M, l[0], x.tinyasr_clock(), 1, 0, err, 512);
      const e = str(err);
      free(l); x.tinyasr_dealloc(err, 512);
      if (!S) throw new Error(e || 'tinyasr_session_new failed');
      postMessage({ type: 'started' });
    } else if (m.type === 'audio') {
      if (S && m.x.length) {
        postMessage({ type: 'events', ev: parseEvents(withPcm(m.x, p => x.tinyasr_session_push(S, p, m.x.length))) });
      }
    } else if (m.type === 'stop') {
      postMessage({ type: 'stopped', ev: stop() });
    } else if (m.type === 'dispose') {
      stop();
      if (M) { x.tinyasr_free(M); M = 0; }
      x = null; MEM = null; vad = null;
    }
  } catch (err) {
    postMessage({ type: 'error', text: String(err && err.stack || err) });
  }
};
