'use strict';

// Interface, touch and audio. Video lives in stream.js, on its own thread.

const $ = (id) => document.getElementById(id);
const stage = $('stage');
const canvas = $('video');
const touchLayer = $('touch');

let worker = null;
let connected = false;
let wantConnected = false;
let everOpened = false;
let reconnectDelay = 1000;
let reconnectTimer = 0;
let serverState = null;
let videoSize = { w: 16, h: 9 };

function send(m) {
  if (connected) worker.postMessage({ t: 'send', m });
}
function report(m) {
  console.warn(m);
  send({ t: 'log', m });
}

// ---------------------------------------------------------------------------
// Image: fits the canvas to its container, keeping the aspect ratio
// ---------------------------------------------------------------------------
function layout() {
  const W = stage.clientWidth;
  const H = stage.clientHeight;
  const scale = Math.min(W / videoSize.w, H / videoSize.h);
  const w = Math.round(videoSize.w * scale);
  const h = Math.round(videoSize.h * scale);
  canvas.style.width = w + 'px';
  canvas.style.height = h + 'px';
  canvas.style.left = Math.round((W - w) / 2) + 'px';
  canvas.style.top = Math.round((H - h) / 2) + 'px';
}
// When the phone rotates, 'resize' may arrive with the old measurements: observe
// the container instead, which reports once the new size is real.
new ResizeObserver(layout).observe(stage);

// ---------------------------------------------------------------------------
// Audio: Opus -> AudioDecoder -> Web Audio with a short margin against dropouts
// ---------------------------------------------------------------------------
const AUDIO_TARGET = 0.045;
const AUDIO_MAX = 0.18; // trimmed if it falls further behind than this
let audioCtx = null;
let audioDecoder = null;
let audioGain = null;
let nextAudioTime = 0;
let audioPlayed = false;
let audioOn = true;
let volume = Number(localStorage.getItem('bsremote-volume')) || 16;

function setupAudio() {
  if (!('AudioDecoder' in window)) return;
  if (!audioCtx) {
    audioCtx = new AudioContext({ latencyHint: 'interactive', sampleRate: 48000 });
    audioGain = audioCtx.createGain();
    audioGain.gain.value = volume;
    // The compressor keeps the volume boost from clipping.
    audioGain.connect(audioCtx.createDynamicsCompressor()).connect(audioCtx.destination);
  }
  audioCtx.resume();
}

// The browser may close the decoder in the background: create it again.
function openAudioDecoder() {
  if (audioDecoder && audioDecoder.state !== 'closed') return;
  const own = new AudioDecoder({
    output: playAudio,
    error: (e) => {
      report(`audio error: ${e.name}: ${e.message}`);
      if (audioDecoder === own) audioDecoder = null;
    },
  });
  audioDecoder = own;
  own.configure({ codec: 'opus', sampleRate: 48000, numberOfChannels: 2 });
}

function onAudio(pts, buffer) {
  if (!audioOn || !audioCtx || audioCtx.state !== 'running') return;
  openAudioDecoder();
  if (audioDecoder.decodeQueueSize > 20) return;
  audioDecoder.decode(new EncodedAudioChunk({ type: 'key', timestamp: pts, data: new Uint8Array(buffer, 10) }));
}

function playAudio(audioData) {
  const n = audioData.numberOfFrames;
  const channels = audioData.numberOfChannels;
  const now = audioCtx.currentTime;
  if (nextAudioTime > now + AUDIO_MAX) { // drop a block to catch up
    audioData.close();
    nextAudioTime = now + AUDIO_TARGET;
    return;
  }
  const buf = audioCtx.createBuffer(channels, n, audioData.sampleRate);
  const tmp = new Float32Array(n);
  for (let c = 0; c < channels; c++) {
    audioData.copyTo(tmp, { planeIndex: c, format: 'f32-planar' });
    buf.copyToChannel(tmp, c);
  }
  audioData.close();
  if (!audioPlayed) { audioPlayed = true; report('first audio played'); }
  if (nextAudioTime < now + 0.005) nextAudioTime = now + AUDIO_TARGET;
  const src = audioCtx.createBufferSource();
  src.buffer = buf;
  src.connect(audioGain);
  src.start(nextAudioTime);
  nextAudioTime += buf.duration;
}

// ---------------------------------------------------------------------------
// Touch: each finger is an independent Android pointer
// ---------------------------------------------------------------------------
const DOWN = 0;
const UP = 1;
const MOVE = 2;
const pointers = new Map(); // pointerId -> { slot, x, y }

function freeSlot() {
  const used = new Set([...pointers.values()].map((p) => p.slot));
  for (let i = 0; i < 10; i++) if (!used.has(i)) return i;
  return -1;
}

function sendTouch(action, p, ev) {
  const r = canvas.getBoundingClientRect(); // actual position at this moment
  const scale = (v) => Math.round(Math.min(1, Math.max(0, v)) * 65535);
  const x = scale((ev.clientX - r.left) / r.width);
  const y = scale((ev.clientY - r.top) / r.height);
  if (action === MOVE && x === p.x && y === p.y) return;
  p.x = x;
  p.y = y;
  if (!connected) return;
  const m = new DataView(new ArrayBuffer(7));
  m.setUint8(0, 0x10);
  m.setUint8(1, action);
  m.setUint8(2, p.slot);
  m.setUint16(3, x);
  m.setUint16(5, y);
  worker.postMessage(m.buffer, [m.buffer]);
}

touchLayer.addEventListener('pointerdown', (ev) => {
  ev.preventDefault();
  const slot = freeSlot();
  if (slot < 0) return;
  const p = { slot, x: -1, y: -1 };
  pointers.set(ev.pointerId, p);
  try { touchLayer.setPointerCapture(ev.pointerId); } catch (_) { /* no capture */ }
  sendTouch(DOWN, p, ev);
});

function onMove(ev) {
  const p = pointers.get(ev.pointerId);
  if (p) sendTouch(MOVE, p, ev);
}
// 'pointerrawupdate' fires as soon as the finger moves; 'pointermove' waits for
// the next screen refresh. Duplicates are discarded by position.
touchLayer.addEventListener('pointerrawupdate', onMove);
touchLayer.addEventListener('pointermove', onMove);

function onUp(ev) {
  const p = pointers.get(ev.pointerId);
  if (!p) return;
  pointers.delete(ev.pointerId);
  sendTouch(UP, p, ev);
}
for (const type of ['pointerup', 'pointercancel', 'lostpointercapture']) touchLayer.addEventListener(type, onUp);
touchLayer.addEventListener('contextmenu', (ev) => ev.preventDefault());
document.addEventListener('touchmove', (ev) => {
  if (!ev.target.closest?.('#panel')) ev.preventDefault(); // the panel does scroll
}, { passive: false });

// ---------------------------------------------------------------------------
// Connection
// ---------------------------------------------------------------------------
function startWorker() {
  if (worker) return;
  worker = new Worker('/static/stream.js');
  const offscreen = canvas.transferControlToOffscreen();
  worker.postMessage({ t: 'canvas', canvas: offscreen }, [offscreen]);
  worker.onerror = (e) => showStatus('Internal error: ' + e.message);
  worker.onmessage = ({ data }) => {
    switch (data.t) {
      case 'audio': onAudio(data.pts, data.data); break;
      case 'size': videoSize = data; layout(); break;
      case 'playing': hideStatus(); break;
      case 'status': showStatus(data.text); break;
      case 'stats': showStats(data.stats); break;
      case 'msg': onServer(data.msg); break;
      case 'open': onOpen(); break;
      case 'closed': onClosed(); break;
    }
  };
}

function connect() {
  clearTimeout(reconnectTimer);
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const token = encodeURIComponent($('token').value.trim());
  try { if (audioDecoder?.state !== 'closed') audioDecoder?.close(); } catch (_) { /* already closed */ }
  audioDecoder = null;
  nextAudioTime = 0;
  showStatus('Connecting…');
  worker.postMessage({ t: 'connect', url: `${proto}//${location.host}/ws?token=${token}` });
}

function disconnect() {
  clearTimeout(reconnectTimer);
  connected = false;
  pointers.clear();
  worker?.postMessage({ t: 'close' });
}

function onOpen() {
  connected = everOpened = true;
  reconnectDelay = 1000;
  localStorage.setItem('bsremote-token', $('token').value.trim());
  $('login').hidden = true;
  $('tools').hidden = false;
  showStatus('Starting video…');
  report(navigator.userAgent);
}

function onClosed() {
  connected = false;
  pointers.clear();
  if (!wantConnected) return;
  if (!everOpened) {
    wantConnected = false;
    showLogin('Could not connect. Check the password and that the program is running on the PC.');
    return;
  }
  showStatus('Connection lost, retrying…');
  reconnectTimer = setTimeout(() => { if (wantConnected && !document.hidden) connect(); }, reconnectDelay);
  reconnectDelay = Math.min(reconnectDelay * 2, 5000);
}

function onServer(msg) {
  switch (msg.t) {
    case 'state':
      serverState = msg;
      if ($('panel').hidden) fillPanel();
      break;
    case 'failed':
      showStatus('PC error: ' + msg.msg);
      setTimeout(() => send({ t: 'restart' }), 1500);
      break;
    case 'replaced':
      wantConnected = false;
      disconnect();
      showLogin('Another device connected.');
      break;
  }
}

function showStatus(text) {
  $('status').textContent = text;
  $('status').hidden = false;
}
function hideStatus() { $('status').hidden = true; }

function showLogin(error) {
  $('login').hidden = false;
  $('tools').hidden = $('resume').hidden = $('panel').hidden = true;
  hideStatus();
  $('loginError').textContent = error || '';
}

async function keepAwake() {
  try { await navigator.wakeLock?.request('screen'); } catch (_) { /* optional */ }
}

async function start() {
  if (!('VideoDecoder' in window) || !canvas.transferControlToOffscreen) {
    $('loginError').textContent = window.isSecureContext
      ? 'This browser does not support WebCodecs. Update it or use Chrome.'
      : 'Allow this address in the browser flags first (see README).';
    return;
  }
  wantConnected = true;
  everOpened = false;
  $('loginError').textContent = '';
  // All of this needs the user gesture (the tap on "Connect").
  setupAudio();
  startWorker();
  connect();
  keepAwake();
  await enterFullscreen();
}

// ---------------------------------------------------------------------------
// Fullscreen and orientation
// ---------------------------------------------------------------------------
let orientation = localStorage.getItem('bsremote-orientation') === 'portrait' ? 'portrait' : 'landscape';

// Orientation lock only works in fullscreen.
async function enterFullscreen() {
  try {
    if (!document.fullscreenElement) {
      await document.documentElement.requestFullscreen?.({ navigationUI: 'hide' });
    }
  } catch (_) { /* iOS */ }
  try {
    await screen.orientation.lock(orientation);
    return true;
  } catch (e) {
    report(`could not rotate to ${orientation}: ${e.name}`);
    return false;
  }
}

$('rotate').addEventListener('click', async () => {
  orientation = stage.clientWidth > stage.clientHeight ? 'portrait' : 'landscape';
  localStorage.setItem('bsremote-orientation', orientation);
  if (!await enterFullscreen()) {
    showStatus('This browser cannot rotate the screen: turn your phone.');
    setTimeout(hideStatus, 2500);
  }
});

$('resume').addEventListener('click', () => {
  $('resume').hidden = true;
  setupAudio();
  enterFullscreen();
});

$('connect').addEventListener('click', start);
$('token').addEventListener('keydown', (e) => { if (e.key === 'Enter') start(); });

document.addEventListener('visibilitychange', () => {
  if (!wantConnected) return;
  if (document.hidden) {
    // Disconnect to lift all fingers and save data; reconnect when coming back.
    disconnect();
  } else {
    keepAwake();
    audioCtx?.resume();
    connect();
    // Fullscreen and audio can only be restored with a tap.
    if (!document.fullscreenElement || audioCtx?.state !== 'running') $('resume').hidden = false;
  }
});

// ---------------------------------------------------------------------------
// Settings panel: every change applies right away
// ---------------------------------------------------------------------------
function fillSelect(sel, values, label, current) {
  sel.replaceChildren(...values.map((v) => new Option(label(v), v, false, v === current)));
}

function fillPanel() {
  const s = serverState;
  if (!s) return;
  fillSelect($('bitrate'), s.options.bitrates, (v) => (v / 1e6) + ' Mbps', s.ceiling);
  fillSelect($('fps'), s.options.fps, (v) => v + ' fps', s.fps);
  fillSelect($('size'), s.options.sizes, (v) => (v ? v + ' px' : 'Native'), s.size);
  $('auto').checked = s.auto;
  $('audio').checked = s.audio;
  $('audio').disabled = !('AudioDecoder' in window);
  $('volume').value = Math.log2(volume);
  fillVolume();
  $('volume').disabled = !s.audio;
}

function applySettings() {
  audioOn = $('audio').checked;
  $('volume').disabled = !audioOn;
  send({
    t: 'set',
    auto: $('auto').checked,
    bitrate: Number($('bitrate').value),
    fps: Number($('fps').value),
    size: Number($('size').value),
    audio: audioOn,
  });
}
for (const id of ['auto', 'bitrate', 'fps', 'size', 'audio']) $(id).addEventListener('change', applySettings);

function fillVolume() { $('volume').style.setProperty('--fill', `${$('volume').value * 20}%`); }
$('volume').addEventListener('input', (e) => {
  volume = 2 ** Number(e.target.value);
  fillVolume();
  localStorage.setItem('bsremote-volume', String(volume));
  if (audioGain) audioGain.gain.value = volume;
});
$('showStats').addEventListener('change', (e) => {
  $('stats').hidden = !e.target.checked;
  localStorage.setItem('bsremote-stats', e.target.checked ? '1' : '');
});

function closePanel() { $('panel').hidden = true; }
$('gear').addEventListener('click', () => { fillPanel(); $('panel').hidden = false; });
$('close').addEventListener('click', closePanel);
$('panel').addEventListener('click', (e) => { if (e.target === $('panel')) closePanel(); });
document.addEventListener('keydown', (e) => { if (e.key === 'Escape') closePanel(); });
$('disconnect').addEventListener('click', () => {
  wantConnected = false;
  disconnect();
  document.exitFullscreen?.().catch(() => {});
  showLogin();
});

function showStats(s) {
  if ($('stats').hidden) return;
  const target = serverState ? ` / ${(serverState.bitrate / 1e6).toFixed(1)}` : '';
  $('stats').textContent =
    `${videoSize.w}x${videoSize.h}  ${s.fps.toFixed(0)} fps\n` +
    `${s.mbps.toFixed(1)}${target} Mbps\n` +
    `ping ${s.rtt.toFixed(0)} ms  decode ${s.decode.toFixed(0)} ms`;
}

(function init() {
  const params = new URLSearchParams(location.search);
  $('token').value = params.get('token') || localStorage.getItem('bsremote-token') || '';
  if (localStorage.getItem('bsremote-stats')) {
    $('showStats').checked = true;
    $('stats').hidden = false;
  }
  layout();
})();
