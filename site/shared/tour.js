// One reader goes down the page with the visitor, and does what each scene is about.
//
//   tour(device, scenes, { turn, line })
//
// `scenes` pairs elements with what .reader.show() takes, or a list of them to go
// through one after another. Between scenes the reader swings to the side, and
// the screen changes there; in the middle of one it faces the visitor. Nothing
// holds the scroll, and a screen the visitor has moved on from stays theirs
// until the next scene.

const smooth = (v) => { v = Math.max(0, Math.min(1, v)); return v * v * (3 - 2 * v); };

export function tour(device, scenes, { turn, line = () => innerHeight / 2 }) {
  const still = matchMedia("(prefers-reduced-motion: reduce)"), walk = device.closest(".walk");
  let at = "0.0", shown = at, wait = 0, frame = 0, facing = 0;

  function look() {
    frame = 0;
    const y = line();
    let i = scenes.findLastIndex(([e]) => e.getBoundingClientRect().top <= y);
    if (i < 0) i = 0;
    const [el, show] = scenes[i], r = el.getBoundingClientRect(), steps = [show].flat();
    const p = Math.max(0, Math.min(.999, (y - r.top) / r.height)), step = Math.floor(p * steps.length);

    const edge = Math.min(p, i === scenes.length - 1 ? 1 : 1 - p) * r.height / innerHeight;
    facing = i === 0 ? 0 : still.matches ? .8 : .86 * smooth(edge * 2.6);
    if (!document.documentElement.classList.contains("is-centred")) turn?.(facing);

    const now = `${i}.${step}`;
    if (now === at) return;
    at = now;
    scenes.forEach(([e], n) => e.classList.toggle("is-on", n === i));
    walk.dataset.scene = el.id;
    clearTimeout(wait); wait = setTimeout(play, 110); // not for scenes only passed on the way
  }
  function play() {
    if (at === shown || !device.reader) return;
    const [i, step] = at.split(".").map(Number), [el, show] = scenes[i];
    shown = at;
    device.reader.show([show].flat()[step]);
    el.dispatchEvent(new CustomEvent("scene", { detail: step }));
  }
  const ask = () => { frame ||= requestAnimationFrame(look); };
  addEventListener("scroll", ask, { passive: true }); addEventListener("resize", ask);
  device.addEventListener("staged", play);
  scenes[0][0].classList.add("is-on"); walk.classList.add("is-live"); look();

  return {
    // What the reader should go back to after it has been moved elsewhere.
    turn: turn && ((f) => turn(f || facing)),
    // A step of the scene on show, picked by hand.
    pick(show) { device.reader?.show(show); },
  };
}
