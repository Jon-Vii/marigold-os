// Brings the reader to the middle of the page, and puts it back.
//
//   centre(device, { dialog, opener, turn })
//
// The device itself moves, with its book open and its keys live. `turn` is what
// solid() gave back; without it the flat reader makes the same move.

const EASE = "cubic-bezier(.3, .75, .15, 1)", TIME = 700;

export function centre(device, { dialog, opener, turn }) {
  const home = device.parentElement, seat = dialog.querySelector(".seat"), rest = [...document.body.children].filter((e) => e !== dialog && !/SCRIPT|NOSCRIPT/.test(e.tagName));
  const still = matchMedia("(prefers-reduced-motion: reduce)");
  let open = false, from = null;

  // Where the untilted reader stands, and how large it is.
  const place = () => {
    const r = device.offsetParent.getBoundingClientRect(), w = device.offsetWidth, h = device.offsetHeight;
    return { x: r.left + device.offsetLeft + w / 2, y: r.top + device.offsetTop + h / 2, size: Math.max(w, h) };
  };
  const move = (to) => { for (const e of [device.previousElementSibling, device]) if (e) to.append(e); };
  function glide(a, b, back) {
    const box = seat.getBoundingClientRect();
    seat.style.transformOrigin = `${b.x - box.left}px ${b.y - box.top}px`;
    const far = { transform: `translate(${a.x - b.x}px, ${a.y - b.y}px) scale(${a.size / b.size})` }, near = { transform: "none" };
    return seat.animate(back ? [near, far] : [far, near], { duration: still.matches ? 0 : TIME, easing: EASE, fill: "both" });
  }

  function show() {
    if (open) return;
    open = true; from = document.activeElement;
    const a = place(), gap = innerWidth - document.documentElement.clientWidth;
    home.style.minHeight = `${home.offsetHeight}px`;
    dialog.hidden = false; move(seat);
    const run = glide(a, place(), false); run.finished.then(() => run.cancel(), () => {});
    turn?.(1);
    document.body.style.paddingRight = `${gap}px`; document.documentElement.style.overflow = "hidden";
    document.documentElement.classList.add("is-centred"); dialog.classList.add("is-open");
    for (const e of rest) e.inert = true;
    dialog.focus({ preventScroll: true });
  }
  async function hide() {
    if (!open) return;
    open = false;
    const b = place(), box = home.getBoundingClientRect(), w = home.clientWidth, style = getComputedStyle(home);
    // The reader's place at home: same shape, as wide as the stage lets it be.
    const mid = { x: box.left + w / 2, y: box.top + (parseFloat(style.paddingTop) + box.height - parseFloat(style.paddingBottom)) / 2, size: homeSize() };
    turn?.(0);
    document.documentElement.classList.remove("is-centred"); dialog.classList.remove("is-open");
    const run = glide(mid, b, true); await run.finished.catch(() => {});
    move(home); run.cancel();
    dialog.hidden = true; home.style.minHeight = ""; document.body.style.paddingRight = ""; document.documentElement.style.overflow = "";
    for (const e of rest) e.inert = false;
    (from && from !== document.body && from.isConnected ? from : opener).focus({ preventScroll: true });
  }
  // What the reader measures at home now, in case the window has changed since.
  function homeSize() {
    const ghost = device.cloneNode(false); ghost.style.cssText = "visibility:hidden;position:absolute"; ghost.removeAttribute("data-reader");
    home.append(ghost); const size = Math.max(ghost.offsetWidth, ghost.offsetHeight); ghost.remove(); return size;
  }

  opener.addEventListener("click", show);
  device.addEventListener("click", (e) => { if (!open && e.target.closest(".glass")) show(); });
  dialog.querySelector(".shut").addEventListener("click", hide);
  dialog.addEventListener("click", (e) => { if (e.target === dialog || e.target === seat) hide(); });
  // Esc closes this, as it does any dialog; before the reader takes it for Back.
  addEventListener("keydown", (e) => {
    if (!open) return;
    if (e.key === "Escape") { e.preventDefault(); e.stopImmediatePropagation(); hide(); }
    // Tab goes round inside.
    else if (e.key === "Tab") {
      const all = [...dialog.querySelectorAll("button")], first = all[0], last = all.at(-1), on = document.activeElement;
      if (e.shiftKey ? on === first || on === dialog : on === last) { e.preventDefault(); (e.shiftKey ? last : first).focus(); }
    }
  }, true);
}
