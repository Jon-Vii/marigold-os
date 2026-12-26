// Draws the reader as a solid object, over the flat one it replaces.
//
//   import { solid } from "../shared/solid.js"; solid(document.querySelector(".device"));
//
// The flat reader stays in the page, tilted by the same matrix and invisible,
// so its buttons keep working for mouse, touch, keyboard and screen readers.
// Lengths are in the "em" of device.css, where the long side (114 mm) is 100.
// It gives back a function that turns the reader to face the visitor (1) or back (0).
// Without WebGL 2 nothing happens and the flat reader stays as it was.

const VERT = `#version 300 es
in vec2 p; void main() { gl_Position = vec4(p, 0., 1.); }`;

const FRAG = `#version 300 es
precision highp float; precision highp int;
uniform sampler2D page, blue;
uniform mat3 pose;               // object to view; x right, y down, z to the viewer
uniform vec2 res, centre;        // canvas size and the reader's centre, device pixels
uniform float em, eye;           // device pixels per em, eye distance in em
uniform int samples;
uniform float facing;            // 1 when turned to the visitor, and so lit more fully
uniform vec3 press;              // key being pressed: x, y, amount
out vec4 o;

const vec2 B = vec2(50., 30.25);          // half the body
const float T = 5.175;                    // 5.9 mm
const vec3 SUN = normalize(vec3(-.46, -.62, .72));

float rr(vec2 p, vec2 h, float r) { vec2 q = abs(p) - h + r; return length(max(q, 0.)) + min(max(q.x, q.y), 0.) - r; }
float slab(float d, float z, float h, float r) { vec2 w = vec2(d + r, abs(z) - h + r); return min(max(w.x, w.y), 0.) + length(max(w, 0.)) - r; }
float smax(float a, float b, float k) { float h = max(k - abs(a - b), 0.) / k; return max(a, b) + h * h * k * .25; }

// Object space: origin at the middle of the front face, landscape as in device.css.
const vec2 GLASS = vec2(3.6, 0.), GH = vec2(41.2, 24.7);
const float KX = -47.7;                   // keys and their places measured from the maker's photograph
float keyFace(vec2 p) { return min(rr(p - vec2(KX, -11.2), vec2(1.05, 9.3), 1.05), rr(p - vec2(KX, 11.2), vec2(1.05, 9.3), 1.05)); }

// Distance, and what was hit: 0 shell, 1 front key, 2 side key, 3 screen.
vec2 map(vec3 p) {
  float zc = p.z + T * .5;
  float body = slab(rr(p.xy, B, 4.4), zc, T * .5, 1.15);
  // The screen lies in a shallow recess with a softened lip.
  float g = rr(p.xy - GLASS, GH + .35, .8);
  body = smax(body, -max(g, -(p.z + .42)), .3);
  // Front keys: a moulded gap, then a pillow a little proud of the face.
  float k = keyFace(p.xy);
  body = smax(body, -max(k - .13, -(p.z + .7)), .16);
  vec2 hit = vec2(body, p.z < -.3 && g < 0. ? 3. : 0.);
  float down = press.z * .38 * exp(-dot(p.xy - press.xy, p.xy - press.xy) * .012);
  float cap = slab(k, p.z + .75 + down, 1.0, .45);
  if (cap < hit.x) hit = vec2(cap, 1.);
  // Side keys.
  float pg = slab(rr(vec2(p.x - 21., zc), vec2(6.9, 1.15), 1.), p.y - 29.9 + (press.y > 28. ? down * 1.4 : 0.), 1.15, .4);
  float pw = slab(rr(vec2(p.x - 39., zc), vec2(3.2, 1.15), 1.), p.y - 29.9, 1.15, .4);
  float s = min(pg, pw); if (s < hit.x) hit = vec2(s, 2.);
  return hit;
}
vec3 normal(vec3 p) {
  const vec2 e = vec2(.045, -.045);
  return normalize(e.xyy * map(p + e.xyy).x + e.yyx * map(p + e.yyx).x + e.yxy * map(p + e.yxy).x + e.xxx * map(p + e.xxx).x);
}
float shade(vec3 p, vec3 l) {
  float r = 1., t = .12;
  for (int i = 0; i < 18; i++) { float d = map(p + l * t).x; r = min(r, 7. * d / t); t += clamp(d, .08, 1.2); if (r < .01 || t > 9.) break; }
  return smoothstep(0., 1., clamp(r, 0., 1.));
}
float occl(vec3 p, vec3 n) { float a = 0., w = 1.; for (int i = 1; i < 5; i++) { float h = .22 * float(i * i) * .5; a += (h - map(p + n * h).x) * w; w *= .62; } return mix(.42, 1., clamp(1. - .8 * a, 0., 1.)); }

// A bright window above left, the page's own gold all round.
vec3 sky(vec3 d) {
  vec3 c = mix(vec3(1., .60, .16), vec3(1., .96, .90), smoothstep(-.35, .75, -d.y * .7 + d.z * .45));
  vec2 w = vec2(dot(d, normalize(vec3(.82, -.35, .45))), dot(d, SUN));
  return c + vec3(1.5, 1.4, 1.2) * smoothstep(.72, .95, w.y);
}

vec4 look(vec2 px) {
  vec2 v = (px - centre) / em;
  vec3 ro = transpose(pose) * vec3(0., 0., eye), rd = transpose(pose) * normalize(vec3(v, -eye));
  // Skip straight to the box round the reader.
  vec3 c = vec3(0., .7, -T * .5 + .2), h = vec3(50.2, 31.2, T * .5 + .4), m = 1. / rd, n0 = m * (ro - c), k0 = abs(m) * h;
  vec3 a = -n0 - k0, b = -n0 + k0; float t0 = max(max(a.x, a.y), a.z), t1 = min(min(b.x, b.y), b.z);
  if (t0 > t1) return vec4(0.);
  float t = t0; vec2 hit = vec2(1., 0.);
  for (int i = 0; i < 64; i++) { hit = map(ro + rd * t); if (hit.x < .006 || t > t1) break; t += hit.x * .92; }
  if (hit.x > .05) return vec4(0.);
  vec3 p = ro + rd * t, n = normal(p), N = pose * n, V = pose * -rd, L = transpose(pose) * SUN;
  float mat = hit.y;
  float sun = max(dot(N, SUN), 0.) * shade(p + n * .05, L), ao = occl(p, n);
  vec3 base = mat == 0. ? vec3(.90, .895, .88) : vec3(.86, .85, .83);
  float rough = mat == 0. ? .5 : .38;
  if (mat == 3. && n.z > .8) {
    vec2 uv = (p.xy - GLASS + GH) / (2. * GH);
    vec2 inb = step(0., uv) * step(uv, vec2(1.));
    float ink = texture(page, clamp(uv, 0., 1.)).r;
    base = mix(vec3(.055, .052, .05), vec3(.93, .915, .865), ink);
    base = mix(vec3(.80, .785, .74), base, inb.x * inb.y);
    rough = .62;
  }
  vec3 amb = mix(vec3(.98, .66, .32), vec3(.94, .93, .92), smoothstep(-.7, .6, -N.y * .75 + N.z * .7));
  vec3 col = base * (amb * .56 * ao + vec3(1., .975, .93) * sun * .52);
  // Broad satin highlight.
  vec3 H = normalize(SUN + V); float nh = max(dot(N, H), 0.), fr = .04 + .96 * pow(1. - max(dot(N, V), 0.), 5.);
  col += vec3(1., .95, .85) * pow(nh, mix(90., 14., rough)) * mix(.34, .05, rough) * sun;
  col += sky(reflect(-V, N)) * fr * mix(.5, .16, rough) * ao;
  return vec4(col * (1. + .15 * facing), 1.);
}

// A soft shadow on the page behind: a close one, and a wide faint one.
float shadow(vec2 px) {
  float d = 0.; vec2 v = (px - centre) / em;
  for (int i = 0; i < 2; i++) {
    float z = i == 0 ? -17. : -25.; vec3 w = vec3(v * (eye - z) / eye, z);
    vec3 a = transpose(pose) * w, l = transpose(pose) * normalize(vec3(-.26, -.46, .85)); float t = (-T * .5 - a.z) / l.z; vec2 q = (a + l * t).xy;
    float e = rr(q, B - 1.5, 6.), soft = i == 0 ? 4.5 : 13.;
    d += (i == 0 ? .30 : .24) * (1. - smoothstep(-soft, soft, e));
  }
  return d;
}

void main() {
  vec2 px = vec2(gl_FragCoord.x, res.y - gl_FragCoord.y); vec4 c = vec4(0.);
  if (samples > 1) { for (int i = 0; i < 4; i++) c += look(px + vec2(i == 0 ? -.125 : i == 1 ? .375 : i == 2 ? .125 : -.375, i == 0 ? -.375 : i == 1 ? -.125 : i == 2 ? .375 : .125)); c *= .25; }
  else c = look(px);
  // A grain of noise keeps the long fade from banding.
  float s = clamp(shadow(px) + (texelFetch(blue, ivec2(mod(px, 64.)), 0).r - .5) / 128., 0., 1.); s *= step(.004, s);
  vec4 sh = vec4(vec3(.40, .11, .0) * s, s);
  o = c + sh * (1. - c.a);
}`;

export async function solid(root, { yaw = -24, pitch = 9, roll = 2.5, sway = 7 } = {}) {
  const canvas = document.createElement("canvas"), gl = canvas.getContext("webgl2", { alpha: true, antialias: false, premultipliedAlpha: true });
  if (!gl) return null;
  const make = (type, src) => { const s = gl.createShader(type); gl.shaderSource(s, src); gl.compileShader(s); if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(s)); return s; };
  const prog = gl.createProgram();
  gl.attachShader(prog, make(gl.VERTEX_SHADER, VERT)); gl.attachShader(prog, make(gl.FRAGMENT_SHADER, FRAG)); gl.linkProgram(prog);
  if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(prog));
  gl.useProgram(prog);
  gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer()); gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
  const slot = gl.getAttribLocation(prog, "p"); gl.enableVertexAttribArray(slot); gl.vertexAttribPointer(slot, 2, gl.FLOAT, false, 0, 0);
  const at = Object.fromEntries(["page", "blue", "pose", "res", "centre", "em", "eye", "samples", "press", "facing"].map((n) => [n, gl.getUniformLocation(prog, n)]));
  const sharp = gl.getExtension("EXT_texture_filter_anisotropic");
  const texture = (unit, src, filter) => {
    const t = gl.createTexture(); gl.activeTexture(gl.TEXTURE0 + unit); gl.bindTexture(gl.TEXTURE_2D, t);
    for (const [k, v] of [[gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE], [gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE], [gl.TEXTURE_MIN_FILTER, filter], [gl.TEXTURE_MAG_FILTER, filter === gl.NEAREST ? filter : gl.LINEAR]]) gl.texParameteri(gl.TEXTURE_2D, k, v);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, src);
  };
  const noise = new Image(); noise.src = new URL("art/paint/even.png", import.meta.url); await noise.decode(); texture(1, noise, gl.NEAREST);
  const blank = document.createElement("canvas"); blank.width = 800; blank.height = 480; const b = blank.getContext("2d"); b.fillStyle = "#fff"; b.fillRect(0, 0, 800, 480);
  texture(0, blank, gl.LINEAR_MIPMAP_LINEAR); gl.generateMipmap(gl.TEXTURE_2D);
  if (sharp) gl.texParameterf(gl.TEXTURE_2D, sharp.TEXTURE_MAX_ANISOTROPY_EXT, 8);
  gl.uniform1i(at.page, 0); gl.uniform1i(at.blue, 1); gl.uniform1f(at.eye, 340);

  canvas.className = "solid"; canvas.setAttribute("aria-hidden", "true"); root.before(canvas); root.classList.add("is-solid");
  const still = matchMedia("(prefers-reduced-motion: reduce)"), now = { x: 0, y: 0, k: 0, f: 0 }, want = { x: 0, y: 0, k: 0, f: 0 }; // f: how far it has turned to face the visitor
  let key = [0, 0], frame = 0, last = 0, shown = true;
  let turned = null, angle = 0, from = null, size = 0; // a change of orientation turns the reader round, from this angle and size

  function place(fine) {
    const dpr = Math.min(devicePixelRatio || 1, 2), w = root.offsetWidth, h = root.offsetHeight, full = Math.max(w, h) / 100;
    const turn = root.classList.contains("portrait") ? -90 : root.classList.contains("flipped") ? 180 : 0;
    if (turned === null || still.matches) { angle = turn; from = null; }
    else if (turn !== turned) from = { angle, size };
    turned = turn;
    const em = size = from ? from.size + (full - from.size) * (1 - Math.abs(turn - angle) / Math.max(1, Math.abs(turn - from.angle))) : full;
    // Room on every side for the shadow, and to turn in.
    const big = Math.max(em, full), side = Math.ceil(big * 34), W = (from ? big * 100 : w) + side * 2, H = (from ? big * 100 : h) + side * 2, pw = Math.round(W * dpr), ph = Math.round(H * dpr);
    canvas.style.cssText = `position:absolute;pointer-events:none;width:${W}px;height:${H}px;left:${root.offsetLeft + (w - W) / 2}px;top:${root.offsetTop + (h - H) / 2}px`;
    if (canvas.width !== pw || canvas.height !== ph) { canvas.width = pw; canvas.height = ph; gl.viewport(0, 0, pw, ph); }
    const away = 1 - now.f, by = sway * (1 - .55 * now.f);
    const tilt = `rotateX(${(pitch * (.3 + .7 * away) + now.y * by * .7).toFixed(3)}deg) rotateY(${(yaw * (.16 + .84 * away) + now.x * by).toFixed(3)}deg) rotateZ(${(roll * away).toFixed(3)}deg)`;
    root.style.transform = `perspective(${em * 340}px) ${tilt}${from ? ` rotateZ(${angle - turn}deg) scale(${em / full})` : ""}`;
    const m = new DOMMatrix(`${tilt} rotateZ(${angle}deg)`);
    gl.uniformMatrix3fv(at.pose, false, [m.m11, m.m12, m.m13, m.m21, m.m22, m.m23, m.m31, m.m32, m.m33]);
    gl.uniform2f(at.res, pw, ph); gl.uniform2f(at.centre, pw / 2, ph / 2); gl.uniform1f(at.em, em * dpr);
    gl.uniform3f(at.press, ...key, now.k); gl.uniform1f(at.facing, now.f); gl.uniform1i(at.samples, fine ? 4 : 1);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  }
  // Only draws while something changes; the last frame is the smooth one.
  function step(t) {
    frame = 0; const dt = Math.min(50, t - (last || t - 16)); last = t; let gap = 0;
    for (const [n, speed] of [["x", 7], ["y", 7], ["k", 26], ["f", 6]]) { now[n] += (want[n] - now[n]) * (1 - Math.exp(-dt * speed / 1000)); gap = Math.max(gap, Math.abs(want[n] - now[n])); }
    if (from) { angle += (turned - angle) * (1 - Math.exp(-dt * 6 / 1000)); if (Math.abs(turned - angle) < .1) { angle = turned; from = null; } }
    const rest = gap < .004 || still.matches; if (rest) Object.assign(now, want);
    place((rest && !from) || dt < 22);
    if (rest && !from) last = 0; else wake();
  }
  const wake = () => { if (!frame && shown) frame = requestAnimationFrame(step); };

  const paint = (page) => { gl.activeTexture(gl.TEXTURE0); gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, page); gl.generateMipmap(gl.TEXTURE_2D); wake(); };
  root.addEventListener("paint", ({ detail }) => paint(detail));
  if (root.page) paint(root.page); // the firmware may have drawn first
  const SPOT = { back: [-47.7, -15.9], ok: [-47.7, -6.5], prev: [-47.7, 6.5], next: [-47.7, 15.9], pageNext: [17.5, 31], pagePrev: [24.5, 31], power: [39, 31] };
  root.addEventListener("pointerdown", (e) => { const k = SPOT[e.target.dataset?.k]; if (!k) return; key = k; want.k = 1; wake(); });
  for (const n of ["pointerup", "pointercancel"]) addEventListener(n, () => { if (want.k) { want.k = 0; wake(); } });
  if (matchMedia("(hover: hover)").matches) addEventListener("pointermove", (e) => {
    if (still.matches) return;
    const r = canvas.getBoundingClientRect(), lim = (v) => Math.max(-1, Math.min(1, v));
    // Hold steady under the pointer, so keys are easy to hit.
    if (root.matches(":hover")) return;
    want.x = lim((e.clientX - r.left - r.width / 2) / innerWidth); want.y = -lim((e.clientY - r.top - r.height / 2) / innerHeight); wake();
  }, { passive: true });
  new IntersectionObserver(([e]) => { shown = e.isIntersecting; if (shown) wake(); }).observe(canvas);
  new ResizeObserver(wake).observe(root); addEventListener("resize", wake);
  new MutationObserver(wake).observe(root, { attributeFilter: ["class"] });
  canvas.addEventListener("webglcontextlost", () => { canvas.remove(); root.classList.remove("is-solid"); root.style.transform = ""; });
  wake();
  return (facing) => { want.f = facing; wake(); };
}
