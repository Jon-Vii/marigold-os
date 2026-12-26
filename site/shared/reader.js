// Runs the MarigoldOS WebAssembly build and wires it to a page.
//
//   <div class="device" data-reader="portrait|landscape|auto">  live reader
//   <canvas class="sheet" data-shot="library|wireless|sleep|plate|...">  one real screen
//   <canvas class="sheet" data-specimen> + <button data-set="typeface">  type settings
//   [data-book="0-7"] opens a shelf book, [data-press="pageNext"] presses a key
//   [data-model="x4|x3"], [data-open], [data-note], [data-fw]          controls
//
// The reader element fires "view" {view, sleeping, book, page} and "frame", and
// keeps the last frame in .firmware.  "paint" carries the canvas of every step of
// a refresh, also left in .page.  Still canvases fire "drawn".
//
// With data-start="home" the page may drive the reader by scrolling: once "staged"
// has fired, .reader.show(scene) puts the firmware on a given screen, and the
// [data-set] buttons change the type on the reader itself.

const base = new URL(".", import.meta.url);
const FILES = { x4: "x4_web_emulator.wasm", x3: "x3_web_emulator.wasm" };
const KEY = { power: 0, back: 1, ok: 2, prev: 3, next: 4, pagePrev: 5, pageNext: 6 };
const VIEW = { home: 0, library: 1, reading: 2, contents: 3, wireless: 4, settings: 5 };
const FIRST_BOOK = 2; // the shelf's first book, "Alice"
const $ = (q, el = document) => el.querySelector(q);
const $$ = (q, el = document) => [...el.querySelectorAll(q)];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const still = matchMedia("(prefers-reduced-motion: reduce)");

const modules = {};
function compile(model) {
  return (modules[model] ??= (async () => {
    const r = await fetch(new URL(FILES[model], base));
    if (!r.ok) throw new Error(`${FILES[model]}: HTTP ${r.status}`);
    return WebAssembly.compile(await r.arrayBuffer());
  })().catch((e) => { delete modules[model]; throw e; }));
}

class Firmware {
  static async boot(model) {
    const f = new Firmware();
    f.w = (await WebAssembly.instantiate(await compile(model))).exports;
    f.w.x4_boot();
    f.width = f.w.x4_width(); f.height = f.w.x4_height();
    return f;
  }
  get snapshot() { return [...new Uint32Array(this.w.memory.buffer, this.w.x4_snapshot_ptr(), 12)]; }
  image() {
    const px = new Uint8ClampedArray(this.w.memory.buffer, this.w.x4_frame_ptr(), this.width * this.height * 4);
    return new ImageData(px.slice(), this.width, this.height);
  }
  text(name) {
    const n = this.w[`x4_epub_${name}_len`]();
    return new TextDecoder().decode(new Uint8Array(this.w.memory.buffer, this.w[`x4_epub_${name}_ptr`](), n));
  }
  epub(bytes, fn) {
    const p = this.w.x4_alloc(bytes.length);
    try {
      new Uint8Array(this.w.memory.buffer, p, bytes.length).set(bytes);
      return this.w[fn](p, bytes.length);
    } finally { this.w.x4_free(p, bytes.length); }
  }
  // Let simulated card and network work finish at once.
  settle() { this.t ??= 1000; for (let i = 0; i < 80; i++) this.w.x4_tick(this.t += 100); }
  // Draw the current frame upright (portrait) on a canvas.
  drawOn(canvas) {
    const c = document.createElement("canvas");
    c.width = this.width; c.height = this.height;
    c.getContext("2d").putImageData(this.image(), 0, 0);
    canvas.width = this.height; canvas.height = this.width;
    const g = canvas.getContext("2d");
    g.translate(0, this.width); g.rotate(-Math.PI / 2); g.drawImage(c, 0, 0);
  }
}

const portrait = (o = {}) => [FIRST_BOOK, o.chapter ?? 0, o.page ?? 0, 3, 0, o.size ?? 1, o.spacing ?? 1,
  o.weight ?? 0, o.typeface ?? 0, 0, o.alignment ?? 0, o.margins ?? 1];

/* ---------------------------------------------------------- live reader */

async function reader(root) {
  root.innerHTML = `<div class="shell">
    <div class="keys top"><button data-k="back" aria-label="First front button"></button><button data-k="ok" aria-label="Second front button"></button></div>
    <div class="keys low"><button data-k="prev" aria-label="Third front button"></button><button data-k="next" aria-label="Fourth front button"></button></div>
    <div class="glass"><canvas role="img" aria-label="Live MarigoldOS screen"></canvas></div>
    <div class="edge pages"><button data-k="pageNext" aria-label="Page forward" title="Page forward"></button><button data-k="pagePrev" aria-label="Page back" title="Page back"></button></div>
    <div class="edge power"><button data-k="power" aria-label="Power" title="Power: sleep and wake"></button></div></div>`;
  const canvas = $("canvas", root), store = `marigold-reader-${root.dataset.reader}`;
  const page = document.createElement("canvas"), pg = page.getContext("2d");
  const books = [];
  const named = {}; // the shelf number of each data-load book
  let own = null; // the last book in data-load, which [data-chapter] buttons open
  let fw, model = "x4", seq = 0, token = 0, busy = false, queued = null, visible = true;
  const staged = root.dataset.start === "home";
  let skew = 0;    // how far simulated time has been run ahead
  let mine = null; // a visitor's own book
  let type = null; // the visitor's type settings, while a scene sets them aside
  const clock = () => performance.now() + skew;
  const note = (t) => $$("[data-note]").forEach((n) => (n.textContent = t));

  function present() {
    const w = Math.max(1, Math.round(canvas.clientWidth * devicePixelRatio)), h = Math.max(1, Math.round(w * page.height / page.width));
    if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h; }
    const g = canvas.getContext("2d");
    g.imageSmoothingQuality = "high"; g.drawImage(page, 0, 0, w, h);
    root.page = page; root.dispatchEvent(new CustomEvent("paint", { detail: page }));
  }
  function orient() {
    const o = fw.snapshot[3];
    root.classList.toggle("portrait", o > 1);
    root.classList.toggle("flipped", o === 1);
  }
  // 1 full, 2 fast, 3 fast-clean; full refreshes are shortened from the panel's ~3.5 s.
  async function refresh(mode) {
    const mine = ++token, img = fw.image();
    busy = true;
    const live = () => mine === token;
    if (mode !== 2 && !still.matches) {
      const inv = new ImageData(img.data.map((v, i) => (i % 4 === 3 ? v : 255 - v)), img.width);
      for (let i = 0; i < (mode === 1 ? 2 : 1); i++) {
        pg.putImageData(inv, 0, 0); present(); await sleep(140); if (!live()) return;
        for (const c of ["#161614", "#eeece2"]) { pg.fillStyle = c; pg.fillRect(0, 0, page.width, page.height); present(); await sleep(110); if (!live()) return; }
      }
    }
    pg.putImageData(img, 0, 0); present();
    root.firmware = { image: img, orientation: fw.snapshot[3] };
    root.dispatchEvent(new Event("frame"));
    if (!still.matches) await sleep(mode === 2 ? 420 : 160);
    if (!live()) return;
    busy = false;
    if (queued !== null) { const k = queued; queued = null; press(k); }
  }
  function changed(force, mode) {
    const now = fw.w.x4_frame_seq();
    if (now === seq && !force) return;
    seq = now; orient(); refresh(mode ?? (fw.w.x4_last_refresh() || 1));
    if (!type) try { localStorage.setItem(store, JSON.stringify(fw.snapshot)); } catch {}
    label();
    root.dispatchEvent(new CustomEvent("view", { detail: { view: fw.w.x4_view(), sleeping: !!fw.w.x4_sleeping(), book: fw.snapshot[0] - FIRST_BOOK, page: fw.snapshot[2], chapter: fw.snapshot[1], own: fw.snapshot[0] === own } }));
  }
  function press(k) {
    if (!fw) return;
    if (busy) { queued = k; return; }
    fw.w.x4_key(k, clock()); changed();
  }
  const redraw = () => { token++; busy = false; queued = null; changed(true, 2); };
  function label() {
    if (!staged) return;
    const s = type ?? fw.snapshot;
    $$("[data-set]").forEach((b) => ($("i", b).textContent = SETTINGS[b.dataset.set][s[AT[b.dataset.set]]] ?? ""));
  }
  // Puts the firmware on a screen. `book` is the name of a data-load file; without one it
  // is the visitor's, and one being read stays on its page. `plain` uses the type
  // the pictures' page numbers were counted in. `serve` starts the wireless shelf, on
  // "wifi" or its own "hotspot". `chapter` opens that line of the book's Contents.
  function show({ view = "home", select = 0, book, page = 0, chapter, orientation = 3, sleeping = false, plain = false, serve }) {
    const settle = () => { for (let i = 0; i < 80; i++) { skew += 100; fw.w.x4_tick(clock()); } };
    settle(); // let whatever was opening finish first
    if (fw.w.x4_view() === VIEW.wireless) { fw.w.x4_key(KEY.back, clock()); settle(); } // and a wireless session end
    const was = fw.snapshot, set = type ?? was, id = book === undefined ? mine ?? own : named[book] ?? own;
    let at = [0, page];
    if (book === undefined && !type && was[0] === id && was[1] + was[2] > 0) at = [was[1], was[2]];
    type = plain ? set : null;
    fw.w.x4_restore(id, ...at, orientation, ...(plain ? portrait() : set).slice(4));
    fw.w.x4_set_view(VIEW[view], select, sleeping ? 1 : 0);
    if (chapter !== undefined) { fw.w.x4_set_view(VIEW.contents, chapter, 0); fw.w.x4_key(KEY.ok, clock()); settle(); }
    if (serve) { fw.w.x4_key(serve === "hotspot" ? KEY.next : KEY.ok, clock()); settle(); }
    redraw();
  }
  if (staged) $$("[data-set]").forEach((b) => b.addEventListener("click", () => {
    if (!fw) return;
    const s = type ?? fw.snapshot, k = AT[b.dataset.set];
    s[k] = (s[k] + 1) % SETTINGS[b.dataset.set].length;
    if (type) return label();
    fw.w.x4_restore(...s); fw.w.x4_set_view(VIEW.reading, 0, 0); redraw();
  }));
  async function load(next) {
    const carry = fw && { snap: fw.snapshot, at: [fw.w.x4_view(), fw.w.x4_selection(), fw.w.x4_sleeping()] };
    const f = await Firmware.boot(next);
    for (const b of books) f.epub(b.bytes, "x4_mount_epub");
    let snap = carry?.snap;
    if (!snap) try { const s = JSON.parse(localStorage.getItem(store)); if (s?.length === 12) snap = s; } catch {}
    if (!snap) { snap = portrait(); if (root.dataset.reader === "landscape" || (root.dataset.reader === "auto" && innerWidth >= 760)) snap[3] = 0; }
    if (!carry && staged) snap[3] = 3;
    f.w.x4_restore(...snap);
    if (carry) f.w.x4_set_view(...carry.at);
    else if (root.dataset.start === "reading") f.w.x4_set_view(VIEW.reading, 0, 0);
    fw = f; model = next; token++; busy = false; queued = null;
    page.width = f.width; page.height = f.height;
    root.classList.toggle("x3", model === "x3");
    $$("[data-model]").forEach((b) => b.setAttribute("aria-pressed", b.dataset.model === model));
    changed(true);
  }
  function openBook(i) {
    if (!fw) return;
    const s = fw.snapshot;
    s[0] = FIRST_BOOK + i; s[1] = s[2] = 0;
    fw.w.x4_restore(...s); fw.w.x4_set_view(VIEW.reading, 0, 0);
    token++; busy = false; queued = null; changed(true);
  }
  $$("[data-book]").forEach((b) => b.addEventListener("click", () => openBook(+b.dataset.book)));
  $$("[data-chapter]").forEach((b) => b.addEventListener("click", () => {
    if (!fw || own === null) return;
    const s = fw.snapshot; s[0] = own; s[1] = s[2] = 0;
    fw.w.x4_restore(...s); fw.w.x4_set_view(VIEW.contents, +b.dataset.chapter, 0); fw.w.x4_key(KEY.ok, clock());
    token++; busy = false; queued = null; changed(true);
  }));
  $$("[data-press]").forEach((b) => b.addEventListener("click", () => press(KEY[b.dataset.press])));
  async function open(file) {
    if (!file || !fw) return;
    if (!/\.epub$/i.test(file.name)) return note(`${file.name} is not an EPUB file.`);
    const bytes = new Uint8Array(await file.arrayBuffer());
    if (!fw.epub(bytes, "x4_load_epub")) return note(`Could not open it: ${fw.text("error") || "unreadable EPUB"}`);
    const title = fw.text("title"), key = title + fw.text("author"), i = books.findIndex((b) => b.key === key);
    if (i >= 0) books[i] = { key, bytes }; else if (books.length < 8) books.push({ key, bytes }); else books[7] = { key, bytes };
    mine = fw.snapshot[0]; note(`${title} is open.`);
    token++; busy = false; changed(true);
  }

  $$("[data-k]", root).forEach((b) => b.addEventListener("click", (e) => { press(KEY[b.dataset.k]); if (e.detail) b.blur(); }));
  $$("[data-model]").forEach((b) => b.addEventListener("click", () => {
    if (b.dataset.model !== model) load(b.dataset.model).catch(() => note("That model could not be loaded. Try again."));
  }));
  const input = Object.assign(document.createElement("input"), { type: "file", accept: ".epub,application/epub+zip" });
  input.addEventListener("change", () => { open(input.files[0]); input.value = ""; });
  $$("[data-open]").forEach((b) => b.addEventListener("click", () => input.click()));
  let depth = 0;
  const drag = (n) => { depth = Math.max(0, n); root.classList.toggle("drag", depth > 0); };
  root.addEventListener("dragenter", (e) => { e.preventDefault(); drag(depth + 1); });
  root.addEventListener("dragover", (e) => e.preventDefault());
  root.addEventListener("dragleave", () => drag(depth - 1));
  root.addEventListener("drop", (e) => { e.preventDefault(); drag(0); open(e.dataTransfer?.files?.[0]); });
  // Keys only drive the reader while it is on screen.
  new IntersectionObserver(([e]) => (visible = e.isIntersecting), { threshold: 0.3 }).observe(root);
  addEventListener("keydown", (e) => {
    if (!visible || e.metaKey || e.ctrlKey || e.altKey || e.defaultPrevented) return;
    const c = e.target.closest?.("a, button, input, select, textarea, esp-web-install-button, ewt-install-dialog");
    if (c && (!root.contains(c) || e.key === "Enter")) return;
    const k = { ArrowLeft: 5, ArrowRight: 6, Enter: 2, Escape: 1, q: 0, Q: 0 }[e.key];
    if (k !== undefined) { e.preventDefault(); press(k); }
  });
  new ResizeObserver(() => fw && present()).observe(canvas);

  await load("x4");
  const files = (root.dataset.load ?? "").split(" ").filter(Boolean).map((url) => fetch(url).then((r) => r.arrayBuffer()).then((b) => [url, new Uint8Array(b)]));
  for (const [url, bytes] of await Promise.all(files)) {
    if (!fw.epub(bytes, "x4_load_epub")) continue;
    books.push({ key: fw.text("title") + fw.text("author"), bytes });
    own = named[url.split("/").pop().replace(".epub", "")] = fw.snapshot[0];
  }
  if (own !== null) { if (staged) fw.w.x4_set_view(VIEW.home, 0, 0); token++; busy = false; changed(true); }
  root.reader = { show, press: (k) => press(KEY[k]) };
  root.dispatchEvent(new Event("staged"));
  // More books for the shelf, fetched once the page is up.
  (async () => {
    for (const url of (root.dataset.shelf ?? "").split(" ").filter(Boolean)) {
      await new Promise((r) => (window.requestIdleCallback ?? setTimeout)(r));
      const bytes = new Uint8Array(await (await fetch(url)).arrayBuffer());
      if (books.length < 8 && fw.epub(bytes, "x4_mount_epub")) books.push({ key: fw.text("title") + fw.text("author"), bytes });
    }
  })().catch(() => {}); // the shelf is only shorter without them
  (function pump() {
    fw.w.x4_tick(clock());
    if (!busy) changed();
    requestAnimationFrame(pump);
  })();
}

/* ---------------------------------------------------------- still screens */

async function shots(list) {
  for (const canvas of list) {
    const f = await Firmware.boot("x4"), kind = canvas.dataset.shot;
    f.w.x4_restore(...portrait()); f.settle();
    if (kind === "plate") {
      const r = await fetch(new URL("art/marigold.epub", base));
      f.epub(new Uint8Array(await r.arrayBuffer()), "x4_load_epub");
    } else if (kind === "sleep") f.w.x4_set_view(0, 0, 1);
    else if (kind === "serving") { f.w.x4_set_view(VIEW.wireless, 0, 0); f.w.x4_key(KEY.ok, f.t); }
    else f.w.x4_set_view(VIEW[kind], 0, 0);
    f.settle(); f.drawOn(canvas); canvas.dispatchEvent(new Event("drawn"));
  }
}

/* ---------------------------------------------------------- type settings */

const SETTINGS = {
  typeface: ["literata", "merriweather"], size: ["small", "medium", "large"], weight: ["regular", "semibold"],
  spacing: ["compact", "normal", "relaxed"], alignment: ["justified", "left"], margins: ["narrow", "book", "wide"],
};
const AT = { size: 5, spacing: 6, weight: 7, typeface: 8, alignment: 10, margins: 11 }; // places in a snapshot
async function specimen(canvas) {
  const f = await Firmware.boot("x4"), now = { typeface: 0, size: 1, weight: 0, spacing: 1, alignment: 0, margins: 1 };
  let book = FIRST_BOOK;
  if (canvas.dataset.specimen) {
    const r = await fetch(canvas.dataset.specimen);
    if (r.ok && f.epub(new Uint8Array(await r.arrayBuffer()), "x4_load_epub")) book = f.snapshot[0];
  }
  const draw = () => {
    const s = portrait({ ...now, page: 1 }); s[0] = book;
    f.w.x4_restore(...s); f.w.x4_set_view(VIEW.reading, 0, 0); f.settle(); f.drawOn(canvas); canvas.dispatchEvent(new Event("drawn"));
    $$("[data-set]").forEach((b) => ($("i", b).textContent = SETTINGS[b.dataset.set][now[b.dataset.set]]));
  };
  $$("[data-set]").forEach((b) => b.addEventListener("click", () => {
    const k = b.dataset.set; now[k] = (now[k] + 1) % SETTINGS[k].length; draw();
  }));
  draw();
}

/* ---------------------------------------------------------- install picker */

const RELEASE = "https://github.com/Jon-Vii/marigold-os/releases/latest/download/";
function installer() {
  const set = (m) => {
    $$("[data-fw]").forEach((a) => { a.href = `${RELEASE}firmware-${m}.bin`; const t = $("[data-fwname]", a); if (t) t.textContent = `firmware-${m}.bin`; });
    $$("[data-selfname]").forEach((e) => (e.textContent = m === "x3" ? "FWUPDX3.BIN" : "FWUPDATE.BIN"));
    $$("[data-cable]").forEach((e) => (e.textContent = m === "x3" ? "the 4-pin pogo cable" : "a USB-C cable"));
    $$("[data-pick]").forEach((b) => b.setAttribute("aria-pressed", b.dataset.pick === m));
    dispatchEvent(new CustomEvent("model", { detail: m }));
  };
  $$("[data-pick]").forEach((b) => b.addEventListener("click", () => set(b.dataset.pick)));
  set("x4");
}

installer();
try {
  await reader($("[data-reader]"));
  if ($("[data-specimen]")) await specimen($("[data-specimen]"));
  await shots($$("[data-shot]"));
  document.documentElement.dataset.ready = "";
} catch (e) {
  console.error(e);
  $$("[data-note]").forEach((n) => (n.textContent = "The live reader could not load. Try reloading the page."));
}
