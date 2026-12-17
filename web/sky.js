// Login artwork: trails of light that swirl down to the phone of someone sitting on a hill.
// The sky is a shader; the hill is drawn once per size. Nothing runs after connecting.
'use strict';

(() => {
  const login = document.getElementById('login');
  const sky = document.getElementById('sky');
  const hill = document.getElementById('hill');
  const still = matchMedia('(prefers-reduced-motion: reduce)');
  const gl = sky.getContext('webgl', { antialias: false, alpha: false });

  const VERTEX = 'attribute vec2 p; void main() { gl_Position = vec4(p, 0., 1.); }';
  const FRAGMENT = `
    #extension GL_OES_standard_derivatives : enable
    precision highp float;
    uniform vec2 size, center, phone;
    uniform float unit, time, rush, core;

    const vec3 COBALT = vec3(.06, .22, .86);
    const vec3 ICE = vec3(.80, .91, 1.);
    const vec3 EMBER = vec3(1., .26, .10);

    float hash(vec2 p) {
      vec3 q = fract(vec3(p.xyx) * .1031);
      q += dot(q, q.yzx + 33.33);
      return fract((q.x + q.y) * q.z);
    }
    // Noise along x that repeats every n, so rings close without a seam.
    float ringNoise(float x, float n, float seed) {
      float i = floor(x), f = fract(x);
      return mix(hash(vec2(mod(i, n), seed)), hash(vec2(mod(i + 1., n), seed)), f * f * (3. - 2. * f));
    }
    float noise(float x, float seed) { return ringNoise(x, 4096., seed); }

    // The swirl is a disc seen in perspective.
    vec2 disc(vec2 px) {
      vec2 q = (px - center) / unit;
      q = mat2(.966, .259, -.259, .966) * q;
      return vec2(q.x, q.y / .40) / max(.2, 1. + .55 * q.y);
    }

    float trails(float r, float turn, float count, float dashes, float speed, float seed) {
      float ring = floor(r * count);
      float h = hash(vec2(ring, seed));
      float x = turn * dashes + h * 91. + time * speed * (.4 + h);
      float dash = smoothstep(.42, .95, ringNoise(x, dashes, ring + seed * 17.));
      float f = fract(r * count) - .5;
      float w = fwidth(r) * count;
      float line = mix(exp(-f * f * 22.), .38, clamp(w * .8, 0., 1.));
      // Rings thinner than a pixel fade to their average instead of flickering.
      return mix(h * h * dash * line, .035, smoothstep(.6, 1.6, w));
    }

    void main() {
      vec2 px = vec2(gl_FragCoord.x, size.y - gl_FragCoord.y);
      vec2 p = disc(px), target = disc(phone);
      float r = length(p), R = length(target);
      float turn = atan(p.y, p.x) / 6.28318 + .5;
      float facing = .5 + .5 * dot(p, target) / max(r * R, .001);

      // Wide bands of density and color.
      float band = noise(r * 9., 3.) * .6 + noise(r * 31., 5.) * .4;
      float fine = noise(r * 120., 7.);
      float main_ = exp(-pow((r - R) / (r < R ? .17 : .085), 2.));
      float inner = exp(-pow((r - R * core) / .05, 2.));
      float hole = smoothstep(R * core * .5, R * core, r);

      vec3 color = mix(COBALT, ICE, smoothstep(.50, .80, band) * .7 + main_ * .35);
      float warm = smoothstep(.55, .72, noise(r * 14. + 4., 11.)) + exp(-pow((r - R * 1.13) / .035, 2.));
      color = mix(color, EMBER, clamp(warm, 0., 1.) * .85 * (1. - .85 * smoothstep(.5, 1., main_)));

      float light = (main_ * 1.5 + inner * .7) * (.15 + .85 * fine) * (.06 + .94 * facing * facing * facing);
      light += .05 * band * hole;
      vec3 sum = color * light;

      float density = hole * (.35 + 1.6 * band * band + main_ + inner);
      float speed = 1. + rush * 14.;
      float t1 = trails(r, turn, 70., 24., .10 * speed, 1.);
      float t2 = trails(r, turn, 150., 60., .20 * speed, 2.);
      float t3 = trails(r, turn, 260., 190., .50 * speed, 4.);
      float spark = hash(vec2(floor(r * 260.), 9.));
      sum += color * density * (t1 * .9 + t2 * 1.1);
      sum += mix(mix(COBALT * 1.6, ICE, spark), EMBER * 1.3, step(.72, spark)) * density * t3 * 1.9;

      // The light gathers where the phone is.
      float d = length((px - phone) / unit * vec2(.75, 1.));
      sum += (ICE * .95 * exp(-d * 9.) + COBALT * .55 * exp(-d * 3.2)) * (1. + rush * 2.5);
      sum *= 1. + rush * .8;

      sum = 1. - exp(-sum * 1.55);
      sum += (hash(gl_FragCoord.xy + fract(time) * 61.) - .5) * .035;
      gl_FragColor = vec4(sum + vec3(.004, .007, .022), 1.);
    }`;

  let uniforms = null;
  if (gl?.getExtension('OES_standard_derivatives')) {
    const program = gl.createProgram();
    for (const [type, source] of [[gl.VERTEX_SHADER, VERTEX], [gl.FRAGMENT_SHADER, FRAGMENT]]) {
      const shader = gl.createShader(type);
      gl.shaderSource(shader, source);
      gl.compileShader(shader);
      gl.attachShader(program, shader);
    }
    gl.linkProgram(program);
    if (gl.getProgramParameter(program, gl.LINK_STATUS)) {
      gl.useProgram(program);
      gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
      gl.enableVertexAttribArray(0);
      gl.bindAttribLocation(program, 0, 'p');
      gl.vertexAttribPointer(gl.getAttribLocation(program, 'p'), 2, gl.FLOAT, false, 0, 0);
      uniforms = Object.fromEntries(['size', 'center', 'phone', 'unit', 'time', 'rush', 'core']
        .map((name) => [name, gl.getUniformLocation(program, name)]));
    } else {
      console.warn(gl.getProgramInfoLog(program));
    }
  }

  // -------------------------------------------------------------------------
  // Hill, trees and the person
  // -------------------------------------------------------------------------
  let scene = null;

  function arrange() {
    const w = innerWidth;
    const h = innerHeight;
    const tall = h > w;
    const title = document.querySelector('#loginForm h1').getBoundingClientRect();
    const slope = (t) => {
      const s = t * t * (3 - 2 * t);
      return tall ? s : t * .45 + s * .55;
    };
    // The form stands on the hill, so the ground passes above the end of the title.
    const right = tall ? title.top - h * .005 : h * .93;
    const end = slope(Math.min(1, title.right / w));
    const left = tall ? right - h * .11 : Math.min(h * .64, (title.top - h * .03 - right * end) / (1 - end));
    const ground = (x) => left + (right - left) * slope(x / w) + Math.sin(x / w * 9) * h * .006;
    const person = clampSize(h * (tall ? .05 : .085), 34, 78);
    const px = w * (tall ? .66 : .52);
    return { w, h, tall, ground, person, px, py: ground(px) };
  }
  const clampSize = (v, min, max) => Math.max(min, Math.min(max, v));

  function random(seed) {
    return () => {
      seed = (seed * 16807) % 2147483647;
      return seed / 2147483647;
    };
  }

  function drawPine(c, x, y, size, rnd) {
    c.beginPath();
    c.moveTo(x, y - size);
    const steps = 9;
    const half = [];
    for (let i = 1; i <= steps; i++) {
      const t = i / steps;
      const reach = size * .25 * t ** .8 * (.75 + rnd() * .5);
      half.push([reach, -size + size * .9 * t], [reach * .42, -size + size * .9 * t - size * .015]);
    }
    for (const [dx, dy] of half) c.lineTo(x + dx, y + dy);
    c.lineTo(x + size * .025, y + size * .05);
    c.lineTo(x - size * .025, y + size * .05);
    for (const [dx, dy] of half.reverse()) c.lineTo(x - dx * (.8 + rnd() * .4), y + dy);
    c.fill();
  }

  // Sitting in profile, knees up, looking at the phone. `s` is the height.
  function drawPerson(c, x, y, s) {
    c.save();
    c.translate(x, y);
    c.scale(s, s);
    c.lineCap = c.lineJoin = 'round';
    const limb = (width, ...points) => {
      c.lineWidth = width;
      c.beginPath();
      points.forEach(([a, b], i) => (i ? c.lineTo(a, b) : c.moveTo(a, b)));
      c.stroke();
    };
    c.beginPath(); // back and hood
    c.moveTo(-.20, .03);
    c.bezierCurveTo(-.34, -.22, -.25, -.55, -.05, -.66);
    c.bezierCurveTo(.07, -.64, .10, -.50, .08, -.34);
    c.lineTo(.10, .03);
    c.fill();
    c.beginPath();
    c.ellipse(.045, -.80, .105, .125, .25, 0, 7);
    c.fill();
    limb(.11, [-.04, -.66], [.02, -.74]);
    limb(.15, [-.08, -.04], [.27, -.33]);
    limb(.115, [.27, -.33], [.35, -.01]);
    limb(.085, [.34, .0], [.46, .015]);
    limb(.085, [-.02, -.54], [.13, -.36], [.29, -.50]);
    c.restore();
  }

  function phoneAt({ px, py, person }) {
    return { x: px + person * .335, y: py - person * .56 };
  }

  function drawHill() {
    const { w, h, ground, person, px, py, tall } = scene;
    const dpr = Math.min(devicePixelRatio || 1, 3);
    hill.width = w * dpr;
    hill.height = h * dpr;
    const c = hill.getContext('2d');
    c.scale(dpr, dpr);
    const rnd = random(77);

    c.fillStyle = c.strokeStyle = '#020308';
    c.beginPath();
    c.moveTo(0, h);
    for (let x = 0; x <= w; x += 4) c.lineTo(x, ground(x));
    c.lineTo(w, h);
    c.fill();
    // Grass
    c.lineWidth = .8;
    c.beginPath();
    for (let x = 0; x < w; x += 1.6) {
      const y = ground(x);
      const blade = person * (.03 + .09 * rnd() ** 3);
      c.moveTo(x, y + 1);
      c.lineTo(x + (rnd() - .35) * blade, y - blade);
    }
    c.stroke();

    const pines = tall
      ? [[.06, 2.5], [.15, 1.6], [.91, 1.25], [.97, 1.8]]
      : [[.035, 3.3], [.085, 2.1], [.115, 1.5], [.735, 1.2], [.765, 1.75], [.90, 1.5], [.925, 2.2], [.95, 1.4]];
    for (const [x, size] of pines) drawPine(c, x * w, ground(x * w) + 3, size * person, rnd);

    drawPerson(c, px, py, person);

    // The phone lights up the face and the ground.
    const phone = phoneAt(scene);
    c.globalCompositeOperation = 'source-atop';
    const glow = c.createRadialGradient(phone.x, phone.y, 0, phone.x, phone.y, person * .5);
    glow.addColorStop(0, 'rgba(190, 220, 255, .75)');
    glow.addColorStop(.25, 'rgba(90, 140, 255, .26)');
    glow.addColorStop(1, 'rgba(30, 70, 220, 0)');
    c.fillStyle = glow;
    c.fillRect(phone.x - person, phone.y - person, person * 2, person * 2);
    c.globalCompositeOperation = 'source-over';
    c.translate(phone.x, phone.y);
    c.rotate(.42);
    c.fillStyle = '#fff';
    c.fillRect(-person * .028, -person * .095, person * .056, person * .19);
  }

  function resize() {
    if (login.hidden) return;
    scene = arrange();
    drawHill();
    const scale = Math.min(devicePixelRatio || 1, 1.5);
    sky.width = scene.w * scale;
    sky.height = scene.h * scale;
    if (uniforms) {
      const phone = phoneAt(scene);
      gl.viewport(0, 0, sky.width, sky.height);
      gl.uniform2f(uniforms.size, sky.width, sky.height);
      gl.uniform2f(uniforms.phone, phone.x * scale, phone.y * scale);
      gl.uniform2f(uniforms.center, scene.w * (scene.tall ? .70 : .74) * scale, scene.h * (scene.tall ? .24 : .27) * scale);
      gl.uniform1f(uniforms.unit, (scene.tall ? scene.h * .62 : scene.h) * scale);
      gl.uniform1f(uniforms.core, scene.tall ? .26 : .42);
    }
    render();
  }

  // -------------------------------------------------------------------------
  // Motion
  // -------------------------------------------------------------------------
  let time = 40;
  let rush = 0;
  let last = 0;
  let running = false;

  function render() {
    if (!uniforms) return;
    gl.uniform1f(uniforms.time, time);
    gl.uniform1f(uniforms.rush, rush);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  }

  function frame(now) {
    if (login.hidden && getComputedStyle(login).display === 'none') {
      running = false;
      return;
    }
    requestAnimationFrame(frame);
    const dt = Math.min(now - last, 100) / 1000;
    if (dt < 1 / 70) return;
    last = now;
    time += dt;
    const goal = login.classList.contains('busy') || login.hidden ? 1 : 0;
    rush += (goal - rush) * Math.min(1, dt * 3);
    render();
  }

  function play() {
    if (login.hidden) return;
    resize();
    if (running || still.matches) return;
    running = true;
    requestAnimationFrame(frame);
  }

  addEventListener('resize', resize);
  new MutationObserver(play).observe(login, { attributeFilter: ['hidden'] });
  play();
  document.fonts.ready.then(resize);
})();
