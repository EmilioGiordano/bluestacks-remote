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

// A PC has network and screen to spare: default to maximum sharpness.
const desktop = matchMedia('(hover: hover) and (pointer: fine)').matches;
const quality = {
  ...(desktop ? { size: 0, bitrate: 80e6 } : {}),
  ...JSON.parse(localStorage.getItem('bsremote-quality') || '{}'),
};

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
// Vivid colors: the user's choice or, if untouched, based on the monitor.
const wideGamut = matchMedia('(color-gamut: p3)');
function isVivid() {
  const saved = localStorage.getItem('bsremote-vivid');
  return desktop && (saved === null ? wideGamut.matches : saved === '1');
}
function applyVivid() { worker?.postMessage({ t: 'vivid', on: isVivid() }); }
wideGamut.addEventListener('change', applyVivid); // moved to another monitor

let audioOn = quality.audio ?? true;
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
  sendPoint(action, p, (ev.clientX - r.left) / r.width, (ev.clientY - r.top) / r.height);
}

// fx, fy: position within the Android screen, from 0 to 1.
function sendPoint(action, p, fx, fy) {
  const scale = (v) => Math.round(Math.min(1, Math.max(0, v)) * 65535);
  const x = scale(fx);
  const y = scale(fy);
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
  if (ev.button !== 0) return; // only the left button touches
  if (pad && !stickTarget() && ev.clientX < innerWidth * 0.45) liftPad(); // the mouse takes over the game's pad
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
// Keyboard: same keys and positions as BlueStacks' key map for this game
// ---------------------------------------------------------------------------
const PAD = { x: 0.2009, y: 0.7143, radius: 0.045, settle: 200, push: 50, rest: 10000 }; // radius relative to the width, times in ms
const PAD_KEYS = { KeyW: [0, -1], KeyA: [-1, 0], KeyS: [0, 1], KeyD: [1, 0] };
const TAP_KEYS = {
  KeyG: [0.7658, 0.9143],
  KeyN: [0.9013, 0.8449],
  KeyH: [0.7704, 0.7327],
  KeyJ: [0.8462, 0.5898],
};
const held = new Set();

function press(id, x, y) {
  const slot = freeSlot();
  if (slot < 0) return null;
  const p = { slot, x: -1, y: -1, fx: x, fy: y };
  pointers.set(id, p);
  sendPoint(DOWN, p, x, y);
  return p;
}
function release(id) {
  const p = pointers.get(id);
  if (!p) return;
  pointers.delete(id);
  sendPoint(UP, p, p.fx, p.fy);
}

// The game's pad appears about 100 ms after touching, centered wherever the
// finger is by then. Touching again for every key would add that delay each
// time, so the finger stays on the pad's center between keys: from there each
// key responds at once.
let pad = null; // { ready, last, since, timer }

function stickTarget() {
  let x = 0;
  let y = 0;
  for (const code of held) {
    x += PAD_KEYS[code]?.[0] ?? 0;
    y += PAD_KEYS[code]?.[1] ?? 0;
  }
  const len = Math.hypot(x, y);
  return len ? { x: x / len, y: y / len } : null;
}

function updatePad() {
  const target = stickTarget();
  if (!pad) {
    if (!target || !press('pad', PAD.x, PAD.y)) return;
    pad = { ready: false, last: target, since: 0, timer: setTimeout(settlePad, PAD.settle) };
  }
  if (target) pad.last = target;
  if (!pad.ready) return;
  clearTimeout(pad.timer);
  // Even the shortest key press lasts long enough for the game to see it.
  const left = pad.since + PAD.push - performance.now();
  if (!target && left > 0) pad.timer = setTimeout(updatePad, left);
  else movePad(target);
}

function settlePad() {
  pad.ready = true;
  movePad(pad.last);
  updatePad(); // the key may have been released while waiting
}

function movePad(target) {
  const p = pointers.get('pad');
  if (!p) return stopPad();
  if (target && !pad.since) pad.since = performance.now();
  if (!target) pad.since = 0;
  p.fx = PAD.x + (target?.x ?? 0) * PAD.radius;
  p.fy = PAD.y + (target?.y ?? 0) * PAD.radius * (videoSize.w / videoSize.h);
  sendPoint(MOVE, p, p.fx, p.fy);
  if (!target) pad.timer = setTimeout(liftPad, PAD.rest);
}

function liftPad() {
  stopPad();
  release('pad');
}

function stopPad() {
  clearTimeout(pad?.timer);
  pad = null;
}

function releaseKeys() {
  held.clear();
  stopPad();
  for (const id of ['pad', ...Object.keys(TAP_KEYS)]) release(id);
}

document.addEventListener('keydown', (ev) => {
  const known = ev.code in PAD_KEYS || ev.code in TAP_KEYS;
  if (!known || ev.ctrlKey || ev.altKey || ev.metaKey || !connected || !$('panel').hidden || !$('login').hidden) return;
  ev.preventDefault();
  if (held.has(ev.code)) return; // key auto-repeat
  held.add(ev.code);
  if (ev.code in PAD_KEYS) updatePad();
  else press(ev.code, ...TAP_KEYS[ev.code]);
});
document.addEventListener('keyup', (ev) => {
  if (!held.delete(ev.code)) return;
  if (ev.code in PAD_KEYS) updatePad();
  else release(ev.code);
});
// 'keyup' does not arrive when switching windows: release everything.
window.addEventListener('blur', releaseKeys);

// ---------------------------------------------------------------------------
// Connection
// ---------------------------------------------------------------------------
function startWorker() {
  if (worker) return;
  worker = new Worker('/static/stream.js');
  const offscreen = canvas.transferControlToOffscreen();
  worker.postMessage({ t: 'canvas', canvas: offscreen, wide: desktop, vivid: isVivid() }, [offscreen]);
  worker.onerror = (e) => showStatus('Internal error: ' + e.message);
  worker.onmessage = ({ data }) => {
    switch (data.t) {
      case 'audio': onAudio(data.pts, data.data); break;
      case 'size': videoSize = data; layout(); break;
      case 'playing': hideStatus(); warnSmall(); break;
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
  const query = new URLSearchParams({ token: $('token').value.trim() });
  for (const [k, v] of Object.entries(quality)) query.set(k, String(Number(v)));
  try { if (audioDecoder?.state !== 'closed') audioDecoder?.close(); } catch (_) { /* already closed */ }
  audioDecoder = null;
  nextAudioTime = 0;
  showStatus('Connecting…');
  worker.postMessage({ t: 'connect', url: `${proto}//${location.host}/ws?${query}` });
}

function disconnect() {
  clearTimeout(reconnectTimer);
  connected = false;
  held.clear();
  stopPad();
  pointers.clear();
  worker?.postMessage({ t: 'close' });
}

function onOpen() {
  connected = everOpened = true;
  reconnectDelay = 1000;
  localStorage.setItem('bsremote-token', $('token').value.trim());
  setBusy(false);
  $('login').hidden = true;
  $('tools').hidden = false;
  showStatus('Starting video…');
  report(navigator.userAgent);
}

function onClosed() {
  connected = false;
  held.clear();
  stopPad();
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
    case 'password':
      if (msg.error) {
        tokenNote(msg.error);
        break;
      }
      // Reconnections use the new one; other devices will have to enter it.
      $('token').value = pendingToken;
      localStorage.setItem('bsremote-token', pendingToken);
      $('newToken').value = '';
      $('tokenForm').hidden = true;
      tokenNote('Password changed');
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

// While connecting, the light of the login artwork speeds up.
function setBusy(busy) {
  $('login').classList.toggle('busy', busy);
  $('connect').textContent = busy ? 'Connecting…' : 'Connect';
}

function showLogin(error) {
  setBusy(false);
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
  setBusy(true);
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
  if (desktop) return true; // nothing to rotate
  try {
    await screen.orientation.lock(orientation);
    return true;
  } catch (e) {
    report(`could not rotate to ${orientation}: ${e.name}`);
    return false;
  }
}

$('rotate').addEventListener('click', async () => {
  if (desktop) {
    if (document.fullscreenElement) document.exitFullscreen();
    else enterFullscreen();
    return;
  }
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

$('loginForm').addEventListener('submit', (e) => {
  e.preventDefault();
  if (!$('login').classList.contains('busy')) start();
});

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
    if ((!desktop && !document.fullscreenElement) || audioCtx?.state !== 'running') $('resume').hidden = false;
  }
});

// ---------------------------------------------------------------------------
// Settings panel: every change applies right away
// ---------------------------------------------------------------------------
function fillSelect(sel, values, label, current) {
  sel.replaceChildren(...values.map((v) => new Option(label(v), v, false, v === current)));
}

// The video cannot have more detail than the BlueStacks window on the PC.
function isSmall() {
  const wanted = serverState?.size || 1920;
  return Math.max(videoSize.w, videoSize.h) < Math.min(wanted, 1920) - 2;
}
function warnSmall() {
  if (!desktop || !isSmall()) return;
  showStatus('Maximize BlueStacks for a sharper image');
  setTimeout(hideStatus, 4000);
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
  $('sizeNote').hidden = !desktop || !isSmall();
  $('vivid').checked = isVivid();
  $('tokenForm').hidden = $('tokenNote').hidden = true;
}

function applySettings() {
  audioOn = $('audio').checked;
  $('volume').disabled = !audioOn;
  Object.assign(quality, {
    auto: $('auto').checked,
    bitrate: Number($('bitrate').value),
    fps: Number($('fps').value),
    size: Number($('size').value),
    audio: audioOn,
  });
  localStorage.setItem('bsremote-quality', JSON.stringify(quality));
  send({ t: 'set', ...quality });
}
for (const id of ['auto', 'bitrate', 'fps', 'size', 'audio']) $(id).addEventListener('change', applySettings);

function fillVolume() { $('volume').style.setProperty('--fill', `${$('volume').value * 20}%`); }
$('volume').addEventListener('input', (e) => {
  volume = 2 ** Number(e.target.value);
  fillVolume();
  localStorage.setItem('bsremote-volume', String(volume));
  if (audioGain) audioGain.gain.value = volume;
});
$('vivid').addEventListener('change', (e) => {
  localStorage.setItem('bsremote-vivid', e.target.checked ? '1' : '0');
  applyVivid();
});
$('showStats').addEventListener('change', (e) => {
  stats.hidden = !e.target.checked;
  layoutStats();
  localStorage.setItem('bsremote-stats', e.target.checked ? '1' : '');
});

let pendingToken = '';
function tokenNote(text) {
  $('tokenNote').textContent = text;
  $('tokenNote').hidden = false;
}
$('changeToken').addEventListener('click', () => {
  $('tokenForm').hidden = !$('tokenForm').hidden;
  $('tokenNote').hidden = true;
  if (!$('tokenForm').hidden) $('newToken').focus();
});
$('tokenForm').addEventListener('submit', (e) => {
  e.preventDefault();
  pendingToken = $('newToken').value.trim();
  if ([...pendingToken].length < 8) tokenNote('Use at least 8 characters');
  else send({ t: 'password', new: pendingToken });
});

function closePanel() { $('panel').hidden = true; }
$('gear').addEventListener('click', () => { releaseKeys(); fillPanel(); $('panel').hidden = false; });
$('close').addEventListener('click', closePanel);
$('panel').addEventListener('click', (e) => { if (e.target === $('panel')) closePanel(); });
document.addEventListener('keydown', (e) => { if (e.key === 'Escape') closePanel(); });
$('disconnect').addEventListener('click', () => {
  wantConnected = false;
  disconnect();
  document.exitFullscreen?.().catch(() => {});
  showLogin();
});

// ---------------------------------------------------------------------------
// Stats box: while the settings are open it can be dragged and resized
// ---------------------------------------------------------------------------
const stats = $('stats');
const STATS_DEFAULT = { x: 0, y: 0, w: 190, h: 64 };
const STATS_MIN = { w: 80, h: 24 };
// x, y: position within the free space, from 0 to 1, so it survives rotation.
let box = { ...STATS_DEFAULT, ...JSON.parse(localStorage.getItem('bsremote-stats-box') || '{}') };
let statsLength = 0;

const clamp = (v, min, max) => Math.max(min, Math.min(max, v));

function layoutStats() {
  const w = clamp(box.w, STATS_MIN.w, innerWidth);
  const h = clamp(box.h, STATS_MIN.h, innerHeight);
  stats.style.width = w + 'px';
  stats.style.height = h + 'px';
  stats.style.left = box.x * (innerWidth - w) + 'px';
  stats.style.top = box.y * (innerHeight - h) + 'px';
  fitStats();
}

// Uses the largest text that fits the box.
function fitStats() {
  const text = $('statsText');
  if (stats.hidden) return;
  let min = 7;
  let max = 72;
  for (let i = 0; i < 8; i++) {
    const size = (min + max) / 2;
    text.style.fontSize = size + 'px';
    const fits = text.scrollWidth <= stats.clientWidth && text.offsetHeight <= stats.clientHeight;
    if (fits) min = size; else max = size;
  }
  text.style.fontSize = min + 'px';
}

let drag = null;
stats.addEventListener('pointerdown', (e) => {
  if ($('panel').hidden || e.button !== 0) return;
  e.preventDefault();
  stats.setPointerCapture(e.pointerId);
  const r = stats.getBoundingClientRect();
  drag = { id: e.pointerId, edge: e.target.dataset.edge || '', x: e.clientX, y: e.clientY, r };
});
stats.addEventListener('pointermove', (e) => {
  if (drag?.id !== e.pointerId) return;
  const { r, edge } = drag;
  const dx = e.clientX - drag.x;
  const dy = e.clientY - drag.y;
  let { left, top, width: w, height: h } = r;
  if (edge) {
    if (edge.includes('e')) w = clamp(w + dx, STATS_MIN.w, innerWidth - left);
    if (edge.includes('s')) h = clamp(h + dy, STATS_MIN.h, innerHeight - top);
  } else {
    left = clamp(left + dx, 0, innerWidth - w);
    top = clamp(top + dy, 0, innerHeight - h);
  }
  box = { x: left / (innerWidth - w || 1), y: top / (innerHeight - h || 1), w, h };
  layoutStats();
});
for (const type of ['pointerup', 'pointercancel']) {
  stats.addEventListener(type, (e) => {
    if (drag?.id !== e.pointerId) return;
    drag = null;
    localStorage.setItem('bsremote-stats-box', JSON.stringify(box));
  });
}
stats.addEventListener('dblclick', () => {
  box = { ...STATS_DEFAULT };
  localStorage.removeItem('bsremote-stats-box');
  layoutStats();
});
window.addEventListener('resize', layoutStats);

function showStats(s) {
  if (stats.hidden) return;
  const target = serverState ? ` / ${(serverState.bitrate / 1e6).toFixed(1)}` : '';
  const items = [
    `${videoSize.w}x${videoSize.h}`,
    `${s.fps.toFixed(0)} fps`,
    `${s.mbps.toFixed(1)}${target} Mbps`,
    `ping ${s.rtt.toFixed(0)} ms`,
    `decode ${s.decode.toFixed(0)} ms`,
  ];
  $('statsText').innerHTML = items.map((t) => `<span>${t.replace(/\d[\d.x/ ]*\d|\d/g, '<b>$&</b>')}</span>`).join('');
  const length = items.join().length;
  if (length !== statsLength) fitStats();
  statsLength = length;
}

(function init() {
  if (desktop) {
    $('rotate').title = 'Fullscreen';
    $('rotate').setAttribute('aria-label', 'Fullscreen');
    $('rotate').querySelector('path').setAttribute('d', 'M4 9V4h5M15 4h5v5M20 15v5h-5M9 20H4v-5');
    $('keys').hidden = $('vividRow').hidden = false;
  }
  const params = new URLSearchParams(location.search);
  $('token').value = params.get('token') || localStorage.getItem('bsremote-token') || '';
  if (localStorage.getItem('bsremote-stats')) {
    $('showStats').checked = true;
    stats.hidden = false;
  }
  layout();
  layoutStats();
})();
