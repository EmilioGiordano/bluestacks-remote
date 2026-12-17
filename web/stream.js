'use strict';

// Stream thread: receives over WebSocket, decodes and draws without touching the
// main thread, which stays free for input and the interface.
//
// Incoming binary:  [type u8][flags u8][pts u64][data]
// Outgoing binary:  touch [0x10][action][finger][x u16][y u16], ack [0x11][n u32]

const WS_VIDEO = 1;
const FLAG_KEY = 1;
const DECODER_TIMEOUT = 2500;
const FREEZE = 400; // ms without a new frame before it is logged
// Extra frames in the decoder that are not considered late yet.
const DECODER_SLACK = 3;

let ws = null;
let canvas = null;
let ctx = null;

let decoder = null;
let codecString = null;
let waitingKey = true;
let vivid = false; // see openDecoder
let preferSoftware = false; // enabled if the hardware decoder draws nothing
let decoderSince = 0;
let decoderFrames = 0;
let inDecoder = 0;
let heldBack = Infinity; // frames this decoder always holds back
let ackTimer = 0;
let lastDraw = 0;
let received = 0;
let acked = 0;
const ack = new DataView(new ArrayBuffer(5));
const arrivals = new Map(); // pts -> arrival time

let stats = newStats();
function newStats() {
  return { frames: 0, bytes: 0, decode: [], gaps: [], rtt: [], last: 0, since: performance.now() };
}

onmessage = ({ data }) => {
  if (data instanceof ArrayBuffer) {
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(data);
    return;
  }
  switch (data.t) {
    case 'canvas':
      canvas = data.canvas;
      ctx = canvas.getContext('2d', {
        alpha: false,
        desynchronized: true,
        colorSpace: data.wide ? 'display-p3' : 'srgb',
      });
      vivid = data.vivid;
      break;
    case 'vivid':
      vivid = data.on;
      resetDecoder();
      sendAck();
      send({ t: 'keyframe' });
      break;
    case 'connect': connect(data.url); break;
    case 'send': send(data.m); break;
    case 'close': close(); break;
  }
};

function send(obj) {
  if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(obj));
}

function report(m) {
  console.warn(m);
  send({ t: 'log', m });
}

function close() {
  const old = ws;
  ws = null;
  old?.close();
  resetDecoder();
}

function connect(url) {
  close();
  const own = new WebSocket(url);
  own.binaryType = 'arraybuffer';
  ws = own;
  received = acked = 0;
  stats = newStats();
  own.onopen = () => { if (ws === own) postMessage({ t: 'open' }); };
  own.onclose = () => {
    if (ws !== own) return; // there is already a newer connection
    ws = null;
    resetDecoder();
    postMessage({ t: 'closed' });
  };
  own.onmessage = (ev) => {
    if (ws !== own) return;
    if (typeof ev.data === 'string') {
      const msg = JSON.parse(ev.data);
      if (msg.t === 'pong') stats.rtt.push(performance.now() - msg.c);
      else if (msg.t === 'session') resetDecoder();
      if (msg.t !== 'pong') postMessage({ t: 'msg', msg });
      return;
    }
    const view = new DataView(ev.data);
    if (view.getUint8(0) === WS_VIDEO) onVideo(view, ev.data);
    else postMessage({ t: 'audio', pts: Number(view.getBigUint64(2)), data: ev.data }, [ev.data]);
  };
}

// --------------------------------------------------------------------- video
function resetDecoder() {
  const old = decoder;
  decoder = codecString = null;
  waitingKey = true;
  inDecoder = 0;
  heldBack = Infinity;
  lastDraw = 0;
  clearTimeout(ackTimer);
  arrivals.clear();
  try { if (old && old.state !== 'closed') old.close(); } catch (_) { /* already closed */ }
}

function codecFromSps(d) {
  const hex = (n) => n.toString(16).padStart(2, '0');
  for (let i = 0; i + 6 < d.length && i < 256; i++) {
    if (d[i] === 0 && d[i + 1] === 0 && d[i + 2] === 1 && (d[i + 3] & 0x1f) === 7) {
      return 'avc1.' + hex(d[i + 4]) + hex(d[i + 5]) + hex(d[i + 6]);
    }
  }
  return null;
}

function openDecoder(codec) {
  resetDecoder();
  codecString = codec;
  decoderSince = decoderFrames = 0;
  const own = new VideoDecoder({
    output: (frame) => {
      if (decoder === own) draw(frame);
      frame.close();
    },
    error: (e) => {
      if (decoder !== own) return;
      report(`decoder error: ${e.name}: ${e.message}`);
      retry('Could not decode the video, retrying…');
    },
  });
  decoder = own;
  // BlueStacks sends its colors to the monitor unconverted; the browser does convert
  // them, and on a wide-gamut monitor they look duller. Declaring the video as
  // Display P3 gets them to the screen almost untouched.
  const color = vivid ? { primaries: 'smpte432', transfer: 'iec61966-2-1' } : { primaries: 'bt709', transfer: 'bt709' };
  const config = {
    codec,
    optimizeForLatency: true,
    colorSpace: { ...color, matrix: 'bt709', fullRange: false },
  };
  if (preferSoftware) config.hardwareAcceleration = 'prefer-software';
  own.configure(config);
  report(`decoder ${codec} software=${preferSoftware} vivid=${vivid}`);
}

function retry(text) {
  preferSoftware = !preferSoftware;
  resetDecoder();
  sendAck();
  postMessage({ t: 'status', text });
  send({ t: 'keyframe' });
}

// Acks slow the server down if the network *or* the decoder falls behind: either
// way it skips frames before encoding them, so delay never builds up.
//
// Phone decoders hold several frames before returning the first one. That is not
// lag: if they were subtracted, the server would stop sending, the decoder would
// keep waiting and the image would freeze. 'heldBack' is the minimum held so far;
// nothing is subtracted until the first image.
function sendAck(all = false) {
  clearTimeout(ackTimer);
  const late = all ? 0 : Math.max(0, inDecoder - heldBack - DECODER_SLACK);
  if (late) ackTimer = setTimeout(unblock, 120);
  const n = received - late;
  if (n <= acked || !ws || ws.readyState !== WebSocket.OPEN) return;
  acked = n;
  ack.setUint8(0, 0x11);
  ack.setUint32(1, n);
  ws.send(ack.buffer);
}

// No frames arriving and no images coming out: the decoder holds more than estimated.
function unblock() {
  heldBack = inDecoder;
  sendAck(true);
}

function onVideo(view, buffer) {
  const now = performance.now();
  received++;
  stats.bytes += buffer.byteLength;
  if (stats.last) stats.gaps.push(now - stats.last);
  stats.last = now;

  const key = (view.getUint8(1) & FLAG_KEY) !== 0;
  const pts = Number(view.getBigUint64(2));
  const data = new Uint8Array(buffer, 10);
  if (key) {
    const codec = codecFromSps(data);
    if (codec && (codec !== codecString || decoder?.state !== 'configured')) openDecoder(codec);
  }
  if (decoder?.state === 'configured' && (key || !waitingKey)) {
    waitingKey = false;
    if (!decoderSince) decoderSince = now;
    arrivals.set(pts, now);
    inDecoder++;
    decoder.decode(new EncodedVideoChunk({ type: key ? 'key' : 'delta', timestamp: pts, data }));
  }
  sendAck();
}

function draw(frame) {
  inDecoder = Math.max(0, inDecoder - 1);
  heldBack = Math.min(heldBack, inDecoder);
  const t = arrivals.get(frame.timestamp);
  const now = performance.now();
  if (lastDraw && now - lastDraw > FREEZE) {
    report(`frozen ${Math.round(now - lastDraw)} ms: ${now - t > FREEZE / 2 ? 'decoder' : 'network or PC'}, in decoder ${inDecoder}, held back ${heldBack}`);
  }
  lastDraw = now;
  arrivals.delete(frame.timestamp);
  const { displayWidth: w, displayHeight: h } = frame;
  if (canvas.width !== w || canvas.height !== h) {
    canvas.width = w;
    canvas.height = h;
    postMessage({ t: 'size', w, h });
  }
  ctx.drawImage(frame, 0, 0, w, h);
  if (t) stats.decode.push(performance.now() - t);
  stats.frames++;
  if (!decoderFrames++) {
    report(`first image ${w}x${h}`);
    postMessage({ t: 'playing' });
  }
  sendAck();
}

// ------------------------------------------------------------- statistics
const pick = (a, q) => (a.length ? a.sort((x, y) => x - y)[Math.floor((a.length - 1) * q)] : 0);

setInterval(() => {
  if (!ws) return;
  send({ t: 'ping', c: performance.now() });
  // Some hardware decoders accept video and never return any frames.
  if (decoder && !decoderFrames && decoderSince && performance.now() - decoderSince > DECODER_TIMEOUT) {
    report(`no image, queue ${decoder.decodeQueueSize}, software=${preferSoftware}`);
    retry('Could not show the video, trying another mode…');
  }
}, 500);

const history = [];
setInterval(() => {
  if (!ws) return;
  const s = stats;
  stats = { ...newStats(), last: s.last };
  const secs = (performance.now() - s.since) / 1000;
  const now = {
    fps: s.frames / secs,
    mbps: (s.bytes * 8) / secs / 1e6,
    decode: pick(s.decode, 0.5),
    decode95: pick(s.decode, 0.95),
    gap95: pick(s.gaps, 0.95),
    gapMax: pick(s.gaps, 1),
    rtt: pick(s.rtt, 0.5),
  };
  postMessage({ t: 'stats', stats: now });
  history.push(now);
  if (history.length === 10) {
    const avg = (k) => history.reduce((a, h) => a + h[k], 0) / history.length;
    const max = (k) => Math.max(...history.map((h) => h[k]));
    send({
      t: 'log',
      m: `${avg('fps').toFixed(1)} fps, ${avg('mbps').toFixed(1)} Mbps, decode+draw ${avg('decode').toFixed(1)} ms ` +
        `(p95 ${max('decode95').toFixed(1)}), ping ${avg('rtt').toFixed(1)} ms, frame gap p95 ${avg('gap95').toFixed(0)} ` +
        `max ${max('gapMax').toFixed(0)} ms`,
    });
    history.length = 0;
  }
}, 1000);
