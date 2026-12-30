'use strict';

/* voice — on-device Chinese speech recognition via tinyasr WebAssembly (GPL-3.0-or-later).
   Assets are served from /tinyasr (worker.js baked in; wasm + models read from the
   tinyasr checkout at runtime). The ~37 MiB model downloads on first use, not at page load. */

const ASR_BASE = '/tinyasr';
const ASR_LANG = 'zh-Hans';

const ASR_WORKLET_SOURCE = `
class P extends AudioWorkletProcessor {
  constructor() { super(); this.r = sampleRate / 16000; this.t = 0; this.p = 0; this.q = 0; this.o = []; }
  process(i) {
    const c = i[0][0]; if (!c) return true;
    const r = this.r, n = c.length, x = new Float32Array(n);
    for (let j = 0; j < n; j++) {
      const a = j > 0 ? c[j - 1] : this.p, b = c[j], d = j + 1 < n ? c[j + 1] : c[j];
      x[j] = r >= 2 ? (a + b + d) / 3 : b;
    }
    let t = this.t;
    while (t < n - 1) {
      const k = Math.floor(t), f = t - k, a = k < 0 ? this.q : x[k];
      this.o.push(a + (x[k + 1] - a) * f); t += r;
    }
    this.t = t - n; this.p = c[n - 1]; this.q = x[n - 1];
    if (this.o.length >= 640) { const o = Float32Array.from(this.o); this.o = []; this.port.postMessage(o, [o.buffer]); }
    return true;
  }
}
registerProcessor("tinyasr-resample", P);`;

const voice = {
  supported: false,
  isRecording: false,
  isPreparing: false,
  token: 0,
  mic: null,
  worker: null,
  listener: null,
  enginePromise: null,
};

function hasGetUserMedia() {
  return !!(navigator.mediaDevices?.getUserMedia || navigator.webkitGetUserMedia);
}

function getUserMedia(constraints) {
  if (navigator.mediaDevices?.getUserMedia) return navigator.mediaDevices.getUserMedia(constraints);
  if (navigator.webkitGetUserMedia) {
    return new Promise((resolve, reject) => {
      navigator.webkitGetUserMedia(constraints, resolve, reject);
    });
  }
  return Promise.reject(new Error('当前浏览器不支持麦克风访问'));
}

async function asrFetchBytes(url, onProgress) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: HTTP ${r.status}`);
  const total = Number(r.headers.get('content-length')) || 0;
  if (!r.body || !onProgress) return r.arrayBuffer();
  const reader = r.body.getReader();
  const parts = [];
  let loaded = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    parts.push(value);
    loaded += value.length;
    onProgress(loaded, total);
  }
  const out = new Uint8Array(loaded);
  let off = 0;
  for (const p of parts) { out.set(p, off); off += p.length; }
  return out.buffer;
}

async function asrGunzip(buf) {
  const b = new Uint8Array(buf, 0, Math.min(2, buf.byteLength));
  if (b[0] !== 0x1f || b[1] !== 0x8b) return buf;
  if (typeof DecompressionStream === 'undefined') {
    throw new Error('当前浏览器不支持解压语音模型（需要 DecompressionStream）');
  }
  return new Response(new Blob([buf]).stream().pipeThrough(new DecompressionStream('gzip'))).arrayBuffer();
}

async function asrLoadWasm() {
  // relaxed-SIMD → SIMD128 → 无 SIMD（部分老内核缺少对应文件时会跳过）
  for (const name of ['tinyasr-relaxed.wasm', 'tinyasr.wasm', 'tinyasr-nosimd.wasm']) {
    try {
      const buf = await asrFetchBytes(`${ASR_BASE}/${name}`);
      if (WebAssembly.validate(buf)) return buf;
    } catch (err) {
      if (!/HTTP 40[34]/.test(String(err.message))) throw err;
    }
  }
  throw new Error('当前浏览器不支持 WebAssembly，无法使用端侧语音识别');
}

function asrWaitFor(worker, type) {
  return new Promise((resolve, reject) => {
    const onMsg = (ev) => {
      const d = ev.data;
      if (d.type === type) { worker.removeEventListener('message', onMsg); resolve(); }
      else if (d.type === 'error') { worker.removeEventListener('message', onMsg); reject(new Error(d.text)); }
    };
    worker.addEventListener('message', onMsg);
  });
}

function asrInitEngine(onProgress) {
  if (voice.enginePromise) return voice.enginePromise;
  let worker = null;
  voice.enginePromise = (async () => {
    worker = new Worker(`${ASR_BASE}/worker.js`);
    worker.onerror = (e) => { voice.enginePromise = null; console.error('tinyasr worker error:', e.message); };
    const ready = asrWaitFor(worker, 'ready');
    const wasm = await asrLoadWasm();
    worker.postMessage({ type: 'init', wasm }, [wasm]);
    await ready;
    onProgress(0.05);

    const vad = await asrGunzip(await asrFetchBytes(`${ASR_BASE}/silero_vad.onnx.gz`));
    const asr = await asrGunzip(await asrFetchBytes(`${ASR_BASE}/zh.tzf.gz`, (loaded, total) => {
      if (total) onProgress(0.05 + 0.9 * loaded / total);
    }));
    const loaded = asrWaitFor(worker, 'loaded');
    worker.postMessage({ type: 'model', asr, vad }, [asr, vad]);
    await loaded;
    onProgress(1);
    return worker;
  })().catch((err) => {
    worker?.terminate();
    voice.enginePromise = null;
    throw err;
  });
  return voice.enginePromise;
}

function asrCloseMic(mic) {
  if ('port' in mic.node) mic.node.port.onmessage = null;
  if ('onaudioprocess' in mic.node) mic.node.onaudioprocess = null;
  mic.src.disconnect();
  mic.node.disconnect();
  mic.sink?.disconnect();
  mic.stream.getTracks().forEach((t) => t.stop());
  void mic.ctx.close();
}

async function asrOpenMic(onChunk) {
  const AudioCtx = window.AudioContext || window.webkitAudioContext;
  if (!AudioCtx) throw new Error('当前浏览器不支持 Web Audio，无法录音');
  let stream;
  try {
    // 模型基于原始音频训练，优先关闭浏览器降噪/自动增益
    stream = await getUserMedia({
      audio: { echoCancellation: false, noiseSuppression: false, autoGainControl: false },
    });
  } catch {
    stream = await getUserMedia({ audio: true });
  }
  const ctx = new AudioCtx();
  try {
    const src = ctx.createMediaStreamSource(stream);
    if (ctx.audioWorklet?.addModule) {
      const url = URL.createObjectURL(new Blob([ASR_WORKLET_SOURCE], { type: 'text/javascript' }));
      try {
        await ctx.audioWorklet.addModule(url);
      } finally {
        URL.revokeObjectURL(url);
      }
      const node = new AudioWorkletNode(ctx, 'tinyasr-resample');
      node.port.onmessage = (ev) => onChunk(ev.data);
      src.connect(node);
      if (ctx.state === 'suspended') await ctx.resume();
      return { stream, ctx, src, node };
    }
    // 老 WebView 没有 AudioWorklet：用 ScriptProcessorNode 做同样的 16 kHz 重采样
    const node = ctx.createScriptProcessor(4096, 1, 1);
    const sink = ctx.createGain();
    sink.gain.value = 0;
    const r = ctx.sampleRate / 16000;
    let t = 0, p = 0, q = 0;
    const o = [];
    node.onaudioprocess = (ev) => {
      const c = ev.inputBuffer.getChannelData(0);
      const n = c.length, x = new Float32Array(n);
      for (let j = 0; j < n; j++) {
        const a = j > 0 ? c[j - 1] : p, b = c[j], d = j + 1 < n ? c[j + 1] : c[j];
        x[j] = r >= 2 ? (a + b + d) / 3 : b;
      }
      let pos = t;
      while (pos < n - 1) {
        const k = Math.floor(pos), f = pos - k, a = k < 0 ? q : x[k];
        o.push(a + (x[k + 1] - a) * f);
        pos += r;
      }
      t = pos - n; p = c[n - 1]; q = x[n - 1];
      while (o.length >= 640) onChunk(Float32Array.from(o.splice(0, 640)));
    };
    src.connect(node);
    node.connect(sink);
    sink.connect(ctx.destination);
    if (ctx.state === 'suspended') await ctx.resume();
    return { stream, ctx, src, node, sink };
  } catch (err) {
    stream.getTracks().forEach((t) => t.stop());
    void ctx.close();
    throw err;
  }
}

function voiceStatus(text, isError) {
  const el = $('#voice-status');
  if (!el) return;
  el.textContent = text || '';
  el.classList.toggle('error', !!isError);
  el.classList.toggle('hidden', !text);
}

function voiceAppendText(text) {
  if (!text) return;
  const input = $('#prompt');
  if (!input) return;
  input.value += text;
  input.focus();
  input.setSelectionRange(input.value.length, input.value.length);
}

function syncVoiceButton() {
  const btn = $('#btn-voice');
  if (!btn) return;
  btn.disabled = !voice.supported || S.busy || voice.isPreparing;
  btn.classList.toggle('recording', voice.isRecording);
  const title = voice.isRecording ? '停止语音输入'
    : voice.supported ? '语音输入（端侧 tinyasr 识别，首次使用需下载模型）'
      : '当前浏览器不支持语音输入（需 HTTPS 或 localhost 环境）';
  btn.title = title;
  btn.setAttribute('aria-label', title);
}

function stopRcodeVoice() {
  const active = voice.mic || voice.isRecording || voice.isPreparing;
  voice.token++;
  const mic = voice.mic;
  voice.mic = null;
  if (mic) asrCloseMic(mic);
  if (active) voice.worker?.postMessage({ type: 'stop' });
  voice.isRecording = false;
  voice.isPreparing = false;
  voiceStatus('');
  syncVoiceButton();
}

async function startRcodeVoice() {
  if (S.busy || voice.isRecording || voice.isPreparing) return;
  const token = ++voice.token;
  voice.isPreparing = true;
  voiceStatus('正在准备端侧语音模型…');
  syncVoiceButton();
  try {
    const worker = await asrInitEngine((ratio) => {
      if (token === voice.token) voiceStatus(`正在下载端侧语音模型 ${Math.round(ratio * 100)}%…`);
    });
    if (token !== voice.token) return;
    voice.worker = worker;
    if (voice.listener) worker.removeEventListener('message', voice.listener);
    const onMsg = (ev) => {
      if (token !== voice.token) return;
      const d = ev.data;
      if (d.type === 'events' || d.type === 'stopped') {
        for (const e of (d.ev || [])) {
          if (e.type === 'commit') {
            const text = (e.words || []).map((w) => w.text).join('');
            if (text) voiceAppendText(text);
          } else if (e.type === 'partial' && voice.mic) {
            const open = (e.open || []).map((w) => w.text).join('');
            const tail = (e.tail || []).map((w) => w.text).join('');
            voiceStatus(open + tail ? `正在识别：${open + tail}` : '正在聆听…');
          }
        }
      } else if (d.type === 'error') {
        voiceStatus(`语音识别出错：${d.text}`, true);
      }
    };
    voice.listener = onMsg;
    worker.addEventListener('message', onMsg);
    worker.postMessage({ type: 'start', lang: ASR_LANG });

    let forwarding = false;
    const mic = await asrOpenMic((x) => {
      if (forwarding && token === voice.token) worker.postMessage({ type: 'audio', x }, [x.buffer]);
    });
    if (token !== voice.token) { asrCloseMic(mic); return; }
    voice.mic = mic;
    forwarding = true;
    voice.isRecording = true;
    voiceStatus('正在聆听…');
  } catch (err) {
    if (token !== voice.token) return;
    const mic = voice.mic;
    voice.mic = null;
    if (mic) asrCloseMic(mic);
    voice.worker?.postMessage({ type: 'stop' });
    const reason = err instanceof Error ? err.message : String(err);
    voiceStatus(
      /getUserMedia|NotAllowedError|Permission|麦克风/i.test(reason) && !window.isSecureContext
        ? '语音输入不可用：需在 HTTPS 或 localhost 环境下访问麦克风'
        : `语音输入不可用：${reason}`,
      true
    );
  } finally {
    if (token === voice.token) {
      voice.isPreparing = false;
      syncVoiceButton();
    }
  }
}

function syncVoiceDisabled() {
  if (S.busy) stopRcodeVoice();
  else syncVoiceButton();
}

function initVoice() {
  const btn = $('#btn-voice');
  if (!btn) return;
  voice.supported = hasGetUserMedia();
  btn.onclick = () => (voice.isRecording ? stopRcodeVoice() : startRcodeVoice());
  syncVoiceButton();
  window.addEventListener('beforeunload', () => {
    const mic = voice.mic;
    if (mic) { asrCloseMic(mic); voice.mic = null; }
    if (voice.listener && voice.worker) voice.worker.removeEventListener('message', voice.listener);
    voice.worker?.postMessage({ type: 'stop' });
  });
}
