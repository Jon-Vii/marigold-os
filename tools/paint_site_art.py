# /// script
# requires-python = ">=3.11"
# dependencies = ["numpy", "scipy", "pillow"]
# ///
"""Paint the marigolds on the project's site, and make the book its reader has open.

    uv run --script tools/paint_site_art.py [gold_ember] [ember_row] [even] [golden_touch]
"""

import math
import pathlib
import sys

import numpy as np
from PIL import Image, ImageDraw
from scipy.ndimage import gaussian_filter, map_coordinates, shift, zoom

OUT = pathlib.Path(__file__).resolve().parent.parent / "site" / "shared" / "art" / "paint"

# Pigments, given as the colour one full layer leaves on white paper.
PIGMENT = {k: -np.log(np.array(v) / 255) for k, v in {
    "lemon": (255, 214, 74), "gold": (253, 176, 28), "orange": (246, 124, 16), "coral": (240, 104, 70),
    "madder": (188, 52, 34), "rose": (238, 140, 128), "sienna": (150, 70, 34), "umber": (92, 50, 36),
    "sap": (126, 146, 62), "olive": (98, 108, 44), "pine": (52, 88, 66), "plum": (96, 50, 74),
}.items()}


def noise(rng, h, w, scale, octaves=3):
    """Smooth noise, about -1..1, with features `scale` pixels across."""
    out, amp = np.zeros((h, w), np.float32), 1.0
    for _ in range(octaves):
        gh, gw = int(h / scale) + 4, int(w / scale) + 4
        g = zoom(rng.standard_normal((gh, gw)).astype(np.float32), (scale, scale) if scale < 2 else math.ceil(scale), order=3 if scale > 3 else 1)
        out += amp * g[:h, :w]
        amp, scale = amp * .5, max(1, scale / 2)
    return out / out.std() * .5


class Sheet:
    def __init__(self, w, h, seed=1, grain=1.0, broad=1.0, blend=3.0):
        self.w, self.h, self.rng, self.blend = w, h, np.random.default_rng(seed), blend
        self.d = np.zeros((h, w, 3), np.float32)
        n = self.rng.standard_normal((h, w)).astype(np.float32)
        tooth = sum(gaussian_filter(n, s) * s * a for s, a in ((1.1, .7), (2.6, 1.0), (6, .5)))
        self.tooth = tooth / tooth.std() * grain
        self.warp = [noise(self.rng, h, w, s) for s in (90, 90, 14, 14)]
        self.pool = noise(self.rng, h, w, 170 * broad, 4 if broad < 2 else 2)
        self.pool2 = noise(self.rng, h, w, 60 * broad, 3 if broad < 2 else 2)

    def wash(self, poly, mix, strength=1.0, edge=.7, rim=5, soft=1.0, wobble=(6, 2), flow=.35, grain=.13, dry=.12, grad=None, hole=None, cover=0.0):
        """Lay one wash. `mix` is a pigment or (pigment, pigment) blended by the pooling noise."""
        pad = int(rim * 4 + soft * 4 + wobble[0] * 3 + 6)
        pts = np.asarray(poly, float)
        x0, y0 = (np.floor(pts.min(0)) - pad).astype(int); x1, y1 = (np.ceil(pts.max(0)) + pad).astype(int)
        cx0, cy0, cx1, cy1 = max(x0, 0), max(y0, 0), min(x1, self.w), min(y1, self.h)
        if cx0 >= cx1 or cy0 >= cy1: return
        im = Image.new("L", (x1 - x0, y1 - y0)); dr = ImageDraw.Draw(im)
        dr.polygon([tuple(p) for p in pts - (x0, y0)], fill=255)
        if hole is not None: dr.polygon([tuple(p) for p in np.asarray(hole) - (x0, y0)], fill=0)
        s = np.s_[cy0:cy1, cx0:cx1]
        yy, xx = np.mgrid[cy0 - y0:cy1 - y0, cx0 - x0:cx1 - x0].astype(np.float32)
        a, b, c, e = (f[s] for f in self.warp)
        m = map_coordinates(np.asarray(im, np.float32) / 255, [yy + a * wobble[0] + c * wobble[1], xx + b * wobble[0] + e * wobble[1]], order=1)
        if soft: m = gaussian_filter(m, soft)
        t = self.tooth[s]
        m = np.clip((m - .5 + t * dry * 4 * m * (1 - m)) * (2.4 if soft < 4 else 1) + .5, 0, 1)
        body = 1 + flow * self.pool[s] + flow * .5 * self.pool2[s]
        ring = m * (1 - gaussian_filter(m, rim)) * 2 * edge
        d = strength * m * np.clip(body, .25, 2) * (1 + grain * t) + strength * ring * np.clip(1 + .8 * self.pool2[s], .1, 2)
        if grad is not None:
            (gx, gy), (hx, hy), g0, g1 = grad
            u = ((xx + x0 - gx) * (hx - gx) + (yy + y0 - gy) * (hy - gy)) / ((hx - gx) ** 2 + (hy - gy) ** 2 + 1e-6)
            d *= g0 + (g1 - g0) * np.clip(u, 0, 1)
        d = np.clip(d, 0, None)
        if cover: self.d[s] *= (1 - cover * m)[..., None]
        if isinstance(mix, tuple):
            k = 1 / (1 + np.exp(-self.blend * (self.pool2[s] + self.pool[s])))[..., None]
            col = PIGMENT[mix[0]] * (1 - k) + PIGMENT[mix[1]] * k
        else: col = PIGMENT[mix]
        self.d[s] += d[..., None] * col

    def lift(self, mask):
        self.d *= (1 - mask)[..., None]

    def spatter(self, x, y, spread, n, mix, size=(1, 6), strength=.7):
        for _ in range(n):
            a, q = self.rng.uniform(0, 6.283), abs(self.rng.normal(0, spread))
            r = size[0] + (size[1] - size[0]) * self.rng.random() ** 3
            self.wash(circle(x + q * math.cos(a), y + q * math.sin(a), r, 14, .12, self.rng), mix, strength, edge=1, rim=max(1.2, r * .3), soft=.6, wobble=(1, .5))

    def save(self, name, quality=88, solid=0):
        """Write the pigment alone, so the page's own colour is the paper."""
        t = np.exp(-self.d); alpha = 1 - t.min(-1); alpha = alpha + (1 - alpha) * solid
        rgb = np.where(alpha[..., None] > .004, (t - (1 - alpha[..., None])) / np.maximum(alpha[..., None], .004), 1)
        px = np.concatenate([np.clip(rgb, 0, 1), alpha[..., None]], -1)
        OUT.mkdir(parents=True, exist_ok=True)
        Image.fromarray((px * 255 + .5).astype(np.uint8), "RGBA").save(OUT / f"{name}.webp", quality=quality, alpha_quality=90, method=5)

    def grey(self):
        return (np.exp(-self.d) @ np.array([.35, .5, .15], np.float32))


def circle(x, y, r, n=60, jag=.05, rng=None, ry=None):
    a = np.linspace(0, 2 * np.pi, n, endpoint=False)
    k = 1 + (rng.normal(0, jag, n) if rng is not None else 0)
    if rng is not None: k = (k + np.roll(k, 1) + np.roll(k, -1)) / 3
    return np.stack([x + r * k * np.cos(a), y + (ry or r) * k * np.sin(a)], 1)


def curve(pts, n=40):
    """Catmull-Rom through the points."""
    p = np.asarray(pts, float); p = np.vstack([2 * p[0] - p[1], p, 2 * p[-1] - p[-2]]); out = []
    for i in range(1, len(p) - 2):
        t = np.linspace(0, 1, n, endpoint=False)[:, None]; a, b, c, d = p[i - 1:i + 3]
        out.append(.5 * (2 * b + (c - a) * t + (2 * a - 5 * b + 4 * c - d) * t ** 2 + (3 * b - a - 3 * c + d) * t ** 3))
    return np.vstack(out + [p[-2][None]])


def ribbon(line, widths):
    t = np.gradient(line, axis=0); nrm = np.stack([-t[:, 1], t[:, 0]], 1) / (np.linalg.norm(t, axis=1)[:, None] + 1e-6)
    w = np.interp(np.linspace(0, 1, len(line)), np.linspace(0, 1, len(widths)), widths)[:, None] / 2
    return np.vstack([line + nrm * w, (line - nrm * w)[::-1]])


# ---- flowers, as geometry both the painter and the engraver draw ----

def petal(rng, ln, wd):
    """Outline of one ruffled petal, base at the origin, pointing along -y."""
    k = rng.integers(3, 6); tip = []
    for i in range(k * 6 + 1):
        t = i / (k * 6); arch = math.sin(math.pi * (t * .8 + .1))
        tip.append(((t - .5) * wd, -ln * (.76 + .24 * arch) - ln * .035 * abs(math.sin(math.pi * k * t)) ** .6 * (1 + .5 * math.sin(9 * t + k)) + ln * .03))
    l = curve([(0, 0), (-wd * .13, -ln * .25), (-wd * .4, -ln * .55), tip[0]], 9)
    r = curve([tip[-1], (wd * .4, -ln * .55), (wd * .13, -ln * .25), (0, 0)], 9)
    return np.vstack([l, tip[1:-1], r])


def bloom(rng, x, y, rad, tilt=.9, turn=0.0, lean=0.0, rings=8, gap=1.0):
    """Petals of one flower, outermost first: dicts with outline, base, tip, ring depth and light."""
    out, cl, sl = [], math.cos(lean), math.sin(lean)
    for k in range(rings):
        t = k / (rings - 1); reach = rad * (1 - t * .84) ; n = round(15 - t * 8); off = rng.uniform(0, 6.28)
        for i in rng.permutation(n):
            a = off + i / n * 6.283 + rng.uniform(-.12, .12); ln = reach * rng.uniform(.9, 1.06); wd = ln * rng.uniform(.5, .64) * gap * (1 + t * .35)
            p = petal(rng, ln, wd); p[:, 0] += np.sin(p[:, 1] / ln * 2) * wd * rng.uniform(-.12, .12)
            q = np.vstack([p, [[wd, 0], [0, 0], [0, -ln]]]); c, s = math.cos(a), math.sin(a)
            q = np.stack([q[:, 0] * c - q[:, 1] * s, (q[:, 0] * s + q[:, 1] * c) * tilt - rad * .2 * t * (1.6 - tilt)], 1)
            q = np.stack([x + q[:, 0] * cl - q[:, 1] * sl, y + q[:, 0] * sl + q[:, 1] * cl], 1)
            d = q[-1] - q[-2]; lit = .5 + .5 * (-.55 * d[0] - .83 * d[1]) / (np.linalg.norm(d) + 1e-6)
            out.append(dict(o=q[:-3], across=q[-3] - q[-2], base=q[-2], tip=q[-1], t=t, lit=lit, wd=wd, ln=ln, a=a))
    return out


def leaf(rng, x, y, ln, ang, pairs=6, wide=1.0):
    """A pinnate leaf: its rib and toothed leaflets."""
    bend = rng.uniform(-.25, .25); u = np.linspace(0, 1, 30); th = ang + bend * u ** 1.5
    rib = np.cumsum(np.stack([np.sin(th), -np.cos(th)], 1), 0) * ln / 30 + (x, y); parts = []
    for i in range(pairs + 1):
        for side in ([0] if i == pairs else [-1, 1]):
            t = .2 + i / pairs * .74 + (side * .02 if side else 0); j = min(29, int(t * 29)); l = ln * (.42 - abs(t - .45) * .36) * rng.uniform(.88, 1.1)
            w = l * .17 * wide; m = 6; pts = [(0, 0)]
            env = lambda q: w * math.sin(math.pi * (q * .84 + .1)) ** .9
            for q in range(m): v = (q + .5) / m; pts += [(-env(v), -l * v), (-env(v) * .8, -l * (v + .05))]
            pts.append((0, -l))
            for q in reversed(range(m)): v = (q + .5) / m; pts += [(env(v) * .8, -l * (v + .05)), (env(v), -l * v)]
            p = np.array(pts); p[:, 0] += (p[:, 1] / l) ** 2 * l * -.12 * side; a = th[j] + side * (1.08 - t * .5); c, s = math.cos(a), math.sin(a)
            mid = np.array([[0, 0], [-.03 * l * side, -l * .5], [-.12 * l * side, -l]])
            R = lambda z: np.stack([z[:, 0] * c - z[:, 1] * s, z[:, 0] * s + z[:, 1] * c], 1) + rib[j]
            parts.append(dict(o=R(p), mid=R(mid), side=side, l=l, w=w))
    return dict(rib=rib, parts=parts, ln=ln)


# ---- painting them ----

def paint_bloom(sh, f, x, y, rad, tilt=.9, lean=0, warm=1.0, cover=.8):
    r = sh.rng; k = rad / 420
    sh.wash(circle(x, y, rad * .97, 70, .1, r, rad * .94 * tilt), ("lemon", "gold"), .6, edge=.2, rim=10 * k + 2, soft=1.4, wobble=(16 * k, 4), flow=.5, cover=.93)
    for p in f:
        t, dark = p["t"], 1 - p["lit"]; b, e = p["base"], p["tip"]; wet = r.random()
        o = b + (p["o"] - b) * .97
        mix = ("lemon", "gold") if wet < .3 - dark * .3 else ("gold", "orange") if wet < .85 - .3 * dark else ("orange", "coral")
        # pale ruffle, then colour run in from the fold while it is wet
        sh.wash(o, mix, (.42 + .3 * dark) * r.uniform(.6, 1.2), edge=r.uniform(.5, 1.5), rim=max(2.0, 5 * k), soft=max(.7, 1.1 * k), wobble=(6 * k, 2 * k), flow=.7, cover=cover * r.uniform(.75, 1.05))
        inner = b + (p["o"] - b) * np.array([.86, .86])
        sh.wash(inner, ("orange", "madder"), (.62 + .55 * dark) * r.uniform(.7, 1.2) * warm, edge=0, rim=3, soft=max(2, p["ln"] * .05), wobble=(10 * k, 3 * k), flow=.7, grad=(b + (e - b) * .84, b + (e - b) * .42, 0, 1.25))
        d = (e - b) / (p["ln"] + 1e-6); n = np.array([-d[1], d[0]]) * p["wd"]
        for q in r.uniform(-.3, .3, r.integers(1, 4)):         # veins, a dry brush
            ln = curve([b + (e - b) * .45 + n * q * .5, b + (e - b) * .66 + n * q * .9, b + (e - b) * r.uniform(.78, .92) + n * q * 1.25], 10)
            sh.wash(ribbon(ln, [5 * k, 4 * k, .6]), ("orange", "madder"), .42 * warm, edge=.3, rim=1.6, soft=.7, wobble=(2 * k, 1), dry=.3)
    sh.wash(circle(x + rad * .16, y + rad * .18 * tilt, rad * .5, 40, .12, r, rad * .42 * tilt), ("orange", "coral"), .4 * warm, edge=0, soft=rad * .13, wobble=(20 * k, 3), flow=.9)


def paint_leaf(sh, lf, mixes=(("sap", "olive"), ("olive", "pine")), strength=1.0, rust=.16):
    r = sh.rng; k = lf["ln"] / 420
    for p in lf["parts"]:
        mix = ("sap", "orange") if r.random() < rust else mixes[int(r.random() < .45)]
        st = strength * r.uniform(.5, 1.05)
        sh.wash(p["o"], mix, st, edge=r.uniform(.4, 1.3), rim=max(2, 5 * k), soft=max(.7, k), wobble=(6 * k + 1, 2 * k), flow=.7, grad=(p["mid"][0], p["mid"][-1], 1.25, .65))
        if p["side"] and r.random() < .75:                     # second glaze on the shaded half
            h = len(p["o"]) // 2 + 1; half = np.vstack([p["o"][:h], curve(p["mid"], 6)[::-1]])
            sh.wash(half, mixes[1], st * .55, edge=.5, rim=3 * k + 1, soft=.8 * k + .5, wobble=(5 * k, 2 * k), flow=.6)
    sh.wash(ribbon(lf["rib"], [7 * k + 2, 4 * k + 1.5, 1.2]), mixes[1], .8 * strength, edge=.5, rim=2, soft=.7, wobble=(3, 1))


def paint_stem(sh, pts, w0, w1, strength=.9):
    ln = curve(pts, 60); n = 9; r = sh.rng
    ws = [w0 + (w1 - w0) * i / n for i in range(n + 1)]
    sh.wash(ribbon(ln, [w * r.uniform(.8, 1.2) for w in ws]), ("sap", "olive"), .7 * strength, edge=1, rim=max(2, w0 * .16), soft=.9, wobble=(5, 1.5), flow=.8)
    side = ln + np.array([w0 * .2, 0]); sh.wash(ribbon(side, [w * r.uniform(.2, .55) for w in ws]), ("olive", "pine"), .7 * strength, edge=.4, rim=2, soft=1.2, wobble=(6, 1.5), flow=1.1)
    return ln


# ---- engraving them ----


# ---- the pictures ----


def stem():
    """The vertical page: a flower, a long stem, and leaves to hang on it."""
    sh = Sheet(2000, 1900, 7, 1, 1.9); r = sh.rng; paint_bloom(sh, bloom(r, 1000, 930, 850, .93, .4, 0, 10), 1000, 930, 850, .93); sh.save("bloom", 86)
    for i, (rad, tl) in enumerate(((300, .78), (250, .82))):
        sh = Sheet(900, 1100, 60 + i); r = sh.rng; sg = 1 if i else -1
        lf = leaf(r, 450 - sg * 60, 760, 330, sg * .9); paint_leaf(sh, lf)
        paint_stem(sh, [(450 + sg * 110, 330), (450 + sg * 60, 620), (450 - sg * 160, 880), (450 - sg * 440, 1060)], 13, 18)
        c = (450 + sg * 110, 310); paint_bloom(sh, bloom(r, *c, rad, tl, 0, sg * .18, 7), *c, rad, tl); sh.spatter(450, 500, 260, 8, "orange", (1, 6)); sh.save(f"side-{i}")
    for i in range(2):
        sh = Sheet(1000, 800, 70 + i); r = sh.rng; sg = 1 if i else -1
        paint_leaf(sh, leaf(r, 500 - sg * 480, 640, 900, sg * 1.12, 8)); sh.save(f"leaf-{i}")
    W, H = 260, 7000; sh = Sheet(W, H, 80); r = sh.rng
    paint_stem(sh, [(130 + 26 * math.sin(i * math.tau * 3 / 14), i * 500 - 200) for i in range(16)], 34, 34); sh.save("stem", 84)


def atkinson(v):
    h, w = v.shape; b = [list(row) + [0, 0, 0] for row in v.tolist()] + [[0] * (w + 3) for _ in range(2)]
    for y in range(h):
        r0, r1, r2 = b[y], b[y + 1], b[y + 2]
        for x in range(w):
            o = r0[x]; n = 1 if o > .5 else 0; r0[x] = n; e = (o - n) / 8
            r0[x + 1] += e; r0[x + 2] += e; r1[x - 1] += e; r1[x] += e; r1[x + 1] += e; r2[x] += e
    return np.array([row[:w] for row in b[:h]])


def two_inks(name, v, masks, lift=.3, inks=((255, 170, 36), (196, 74, 14), (222, 150, 62))):
    """Print a bed on paper in marigold ink, shaded with a second, deeper ink; a third draws the leaves."""
    petal = masks > .5; lit = np.clip(v, 0, 1) ** .5; tone = np.where(petal, lift + .74 * lit, 1 - .62 * np.clip(v / .5, 0, 1) ** .8); dark = atkinson(tone) == 0
    im = np.zeros((*v.shape, 4), np.uint8); a, b, c = ((*i, 255)[:4] for i in inks); im[petal] = a; im[dark & petal] = b; im[dark & ~petal] = c
    OUT.mkdir(parents=True, exist_ok=True); Image.fromarray(im, "RGBA").quantize(4).save(OUT / f"{name}.png", optimize=True)


def modelled(sh, g, fl):
    """Flowers for `two_inks`, over the leaves on `sh`, with every petal lit and casting a shadow on the one below."""
    H, W = sh.h, sh.w; T = np.exp(-sh.d); pig = np.clip((1 - T[..., 2]) * 1.6 - .1, 0, 1); v = np.clip(T[..., 1] * 1.1 - .28, 0, 1) * .62 * pig; v[v < .035] = 0; masks = np.zeros((H, W), np.float32)
    for x, y, q, tilt, le in fl:
        k = q / 200; pad = int(30 * k) + 8
        for p in bloom(g, x, y, q, tilt, 0, le, 9 if q > 180 else 7 if q > 70 else 5):
            pts = p["o"]; x0, y0 = np.maximum(np.floor(pts.min(0)) - pad, 0).astype(int); x1, y1 = np.minimum(np.ceil(pts.max(0)) + pad, (W, H)).astype(int)
            if x0 >= x1 or y0 >= y1: continue
            w, h = int(x1 - x0), int(y1 - y0); im = Image.new("L", (w * 3, h * 3)); ImageDraw.Draw(im).polygon([tuple(c) for c in (pts - (x0, y0)) * 3], fill=255)
            m = np.asarray(im.resize((w, h), Image.BOX), np.float32) / 255; s = np.s_[y0:y1, x0:x1]; b, e = p["base"], p["tip"]; d = e - b; yy, xx = np.mgrid[y0:y1, x0:x1].astype(np.float32)
            along = np.clip(((xx - b[0]) * d[0] + (yy - b[1]) * d[1]) / (d @ d + 1e-6), 0, 1); across = ((xx - b[0]) * -d[1] + (yy - b[1]) * d[0]) / (np.linalg.norm(d) * p["wd"] + 1e-6)
            v[s] *= 1 - .8 * shift(gaussian_filter(m, max(1.2, 6 * k)), (5 * k, 3 * k), order=1) * (masks[s] > .5)
            ball = .94 - .3 * ((xx - x) * .5 + (yy - y) * .85) / q; vein = .07 * np.cos(across * 26) * (1 - along)
            lit = np.clip((.1 + 1.0 * along ** 1.5 + vein) * ball * (.72 + .36 * p["lit"]), .02, 1.05); v[s] = v[s] * (1 - m) + lit * m; masks[s] = np.maximum(masks[s], m)
    return np.where(masks > .5, v ** 2.1, v), masks


# See-through inks for a gold page, so one drawing suits any shade of it: lit petal, shadow, leaf.
ON_GOLD = ((255, 240, 190, 74), (202, 56, 0, 138), (202, 66, 0, 66))


def gold_large(name="gold-large", inks=ON_GOLD, lift=.1):
    """A few large flowers round the reader, which stands at (1500, 700)."""
    sh = Sheet(2300, 1280, 23, .6); g = np.random.default_rng(5)
    fl = [(1860, 180, 250, .93, .1), (1130, 900, 215, .86, -.1), (1960, 780, 310, .94, -.1), (640, 1040, 150, .8, .1), (240, 1060, 200, .82, 0)]
    fl = [(x, y + 180, *z) for x, y, *z in fl]
    for x, y, q, *_ in fl:
        for a in (-2.4, -1.5, -.6, .5, 1.4, 2.3): paint_leaf(sh, leaf(g, x + 60 * math.sin(a), y - 60 * math.cos(a), q * 1.55, a + g.uniform(-.2, .2), 6), strength=.8, rust=0)
    two_inks(name, *modelled(sh, g, fl), lift, inks)


def even():
    """A 64 px tile of blue noise with every level equally common, for dithering at any density."""
    a = np.random.default_rng(3).random((64, 64))
    for _ in range(60): a = a - gaussian_filter(a, 1.9, mode="wrap"); a = a.ravel().argsort().argsort().reshape(64, 64) / 4095
    Image.fromarray((a * 255).round().astype(np.uint8), "L").save(OUT / "even.png", optimize=True)


def gold_ember(): gold_large("gold-ember", ((244, 128, 20), (176, 48, 0), (202, 66, 0, 84)), .2)


def ember_row(W=2880, H=360):
    """The row that closes the page: whole plants, solid leaf over solid leaf, repeating sideways without a seam."""
    g = np.random.default_rng(31); v = np.zeros((H, W), np.float32); kind = np.zeros((H, W), np.uint8)
    def lay(pts, tone, what, soft=2.5, off=(3, 2), dark=.55):
        for dx in (-W, 0, W):
            q = np.asarray(pts, float) + (dx, 0); pad = int(soft * 3 + 4); x0, y0 = np.maximum(np.floor(q.min(0)) - pad, 0).astype(int); x1, y1 = np.minimum(np.ceil(q.max(0)) + pad, (W, H)).astype(int)
            if x0 >= x1 or y0 >= y1: continue
            w, h = int(x1 - x0), int(y1 - y0); im = Image.new("L", (w * 3, h * 3)); ImageDraw.Draw(im).polygon([tuple(c) for c in (q - (x0, y0)) * 3], fill=255)
            m = np.asarray(im.resize((w, h), Image.BOX), np.float32) / 255; s = np.s_[y0:y1, x0:x1]; yy, xx = np.mgrid[y0:y1, x0:x1].astype(np.float32)
            v[s] *= 1 - dark * shift(gaussian_filter(m, soft), off, order=1); on = m > .5; v[s][on] = np.clip(tone(xx - dx, yy), .03, 1)[on]; kind[s][on] = what
    def frond(x, y, ln, ang, light):
        lf = leaf(g, x, y, ln, ang, 7, 1.12)
        for p in lf["parts"]:
            a, b = p["mid"][0], p["mid"][-1]; d = (b - a) / p["l"]; sg = 1 if d[1] * .5 + d[0] * -.8 > 0 else -1; lit = light * g.uniform(.9, 1.08)
            def tone(xx, yy):
                c = (xx - a[0]) * -d[1] + (yy - a[1]) * d[0]; u = ((xx - a[0]) * d[0] + (yy - a[1]) * d[1]) / p["l"]
                return lit * (.72 + .3 * u + np.where(c * sg > 0, .14, -.14)) * np.where(np.abs(c) < .7, .45, 1)
            lay(p["o"], tone, 2, 2, (2, 1), .4)
        lay(ribbon(lf["rib"], [4, 3, 1.4]), lambda xx, yy: np.full(xx.shape, light * .5, np.float32), 2, 1, (1, 1), .3)
    def stem(x, y, w):
        c = curve([(x, y), (x + g.uniform(-8, 8), (y + H) / 2), (x + g.uniform(-14, 14), H + 20)], 30)
        lay(ribbon(c, [w * .8, w]), lambda xx, yy: .8 - .5 * (xx - np.interp(yy, c[:, 1], c[:, 0]) + w / 2) / w, 2)
        return c
    def flower(x, y, q):
        t, le = .82 + g.uniform(-.05, .06), g.uniform(-.14, .14); k = q / 200
        for p in bloom(g, x, y, q, t, 0, le, 7 if q > 70 else 6):
            b, d = p["base"], p["tip"] - p["base"]; n = np.linalg.norm(d) * p["wd"] + 1e-6
            def tone(xx, yy):
                u = np.clip(((xx - b[0]) * d[0] + (yy - b[1]) * d[1]) / (d @ d + 1e-6), 0, 1); c = ((xx - b[0]) * -d[1] + (yy - b[1]) * d[0]) / n
                return np.clip((.1 + u ** 1.5 + .07 * np.cos(c * 26) * (1 - u)) * (.94 - .3 * ((xx - x) * .5 + (yy - y) * .85) / q) * (.72 + .36 * p["lit"]), .02, 1.05) ** 2.1
            lay(p["o"], tone, 1, max(1.2, 6 * k), (5 * k, 3 * k), .8)
    def bud(x, y, q):
        for a in (-.42, .42, -.16, .2, 0):
            c, s = math.cos(a), math.sin(a); o = petal(g, q * 1.5, q * .8) @ np.array([[c, s], [-s, c]]) + (x, y)
            lay(o, lambda xx, yy: np.clip((y - yy) / q / 1.5, 0, 1) ** 2 * .8 + .06, 1, 2, (1, 1), .5)
        cup = np.array([(x - q * .2, y + q * .5), (x - q * .5, y - q * .1), (x - q * .42, y - q * .7), (x - q * .2, y - q * .42), (x, y - q * .75), (x + q * .2, y - q * .42), (x + q * .42, y - q * .7), (x + q * .5, y - q * .1), (x + q * .2, y + q * .5)])
        lay(cup, lambda xx, yy: .62 - .4 * (xx - x) / q, 2, 2)
    # (x, height of the head, radius); nothing regular about the spacing, no gap wider than a plant
    tall = [(170, 236, 82), (640, 176, 62), (800, 250, 80), (1270, 214, 76), (1700, 182, 64), (1850, 246, 82), (2330, 222, 74), (2690, 190, 66)]
    low = [(30, 100, 74), (345, 112, 90), (545, 84, 64), (940, 106, 84), (1130, 88, 62), (1450, 110, 92), (1610, 82, 58), (2010, 104, 82), (2190, 116, 70), (2500, 108, 90), (2835, 86, 60)]
    buds = [(455, 226, 19), (1065, 250, 20), (1105, 204, 15), (1555, 236, 19), (2120, 258, 19), (2600, 250, 20), (2790, 206, 15)]
    for x in range(0, W, 45): frond(x + g.uniform(-16, 16), H + 30, g.uniform(150, 225), g.uniform(-.55, .55), 1.12)
    for x, h, q in buds: stem(x, H - h + q * .4, 5); frond(x, H - h * .55, 80, -.8, .95); frond(x, H - h * .42, 86, .8, .95); bud(x, H - h, q)
    for x, h, q in tall:
        stem(x, H - h + q * .4, 10)
        for sg in (-1, 1): frond(x, H - h * .3, q * 1.75, sg * g.uniform(.75, 1.0), .88)
    for x, h, q in tall: flower(x, H - h, q)
    for x, h, q in low:
        for sg in (-1, 1): frond(x + sg * q * .3, H + 6, q * 1.75, sg * g.uniform(.6, .9), .74)
        flower(x, H - h, q)
    for x in range(0, W, 40): frond(x + g.uniform(-14, 14), H + 26, g.uniform(58, 84), g.uniform(-.9, .9), .62)
    gap = (kind == 0) & (np.maximum.accumulate(kind, 0) > 0) & (np.arange(H)[:, None] > H - 80); kind[gap] = 2; v[gap] = .2   # deep shade between the leaves
    tone = np.where(kind == 1, .2 + .74 * np.sqrt(np.clip(v, 0, 1)), np.where(kind == 2, .12 + .84 * np.clip(v, 0, 1), 1)); dark = atkinson(tone) == 0
    im = np.zeros((H, W, 4), np.uint8)
    for k, (hi, lo) in {1: ((244, 128, 20), (176, 48, 0)), 2: ((246, 200, 122), (190, 112, 34))}.items(): im[kind == k] = (*hi, 255); im[(kind == k) & dark] = (*lo, 255)
    OUT.mkdir(parents=True, exist_ok=True); Image.fromarray(im, "RGBA").quantize(5).save(OUT / "ember-row.png", optimize=True)


# ---- light: shadows, sun prints and garlands ----


def golden_touch():
    """The book the site's reader has open: Hawthorne's story with Walter Crane's own pictures
    (1893), both from Project Gutenberg #32242 and kept in golden-touch.txt and crane/."""
    import io, re, zipfile
    text = (OUT.parent / "golden-touch.txt").read_text().replace("&", "&amp;").replace("--", "—")
    text = re.sub(r'(^|[\s(—])"', r"\1“", text); text = text.replace('"', "”"); text = re.sub(r"(^|[\s(—“])'", r"\1‘", text).replace("'", "’"); text = re.sub(r"_(.+?)_", r"<em>\1</em>", text)
    alt = {"midas1": "The stranger appearing to Midas", "midas2": "Midas’ daughter turned to gold", "midas3": "Midas with the pitcher"}
    body = "".join(f'<p><img src="{p[1:-1]}.jpg" alt="{alt[p[1:-1]]}"/></p>' if p[0] == "[" else f"<p>{p}</p>" for p in text.strip().split("\n\n"))
    crop = {"midas1": (24, 26, 371, 572), "midas2": (27, 26, 375, 572), "midas3": (26, 28, 367, 573)}
    # The banner is printed in pale orange, which is only dark to blue light.
    top = np.asarray(Image.open(OUT.parent / "crane/golden02top.jpg").convert("RGB"), np.float32)[..., 2]; top = np.clip((top - 95) / 105, 0, 1)
    banner = io.BytesIO(); Image.fromarray((top * 255).astype(np.uint8), "L").save(banner, "PNG", optimize=True)
    head = '<?xml version="1.0" encoding="utf-8"?>\n'
    page = lambda t, b: head + f'<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops" xml:lang="en"><head><title>{t}</title></head><body>{b}</body></html>'
    with zipfile.ZipFile(OUT.parent / "golden-touch.epub", "w", zipfile.ZIP_DEFLATED) as z:
        def put(name, data, how=zipfile.ZIP_DEFLATED):
            i = zipfile.ZipInfo(name, (2026, 1, 1, 0, 0, 0)); i.compress_type = how; z.writestr(i, data)
        put("mimetype", "application/epub+zip", zipfile.ZIP_STORED)
        put("META-INF/container.xml", head + '<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>')
        plates = "".join(f'<item id="{k}" href="{k}.jpg" media-type="image/jpeg"/>' for k in alt)
        put("book.opf", head + f'<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="id">marigold-golden-touch</dc:identifier><dc:title>The Golden Touch</dc:title><dc:creator>Nathaniel Hawthorne</dc:creator><dc:language>en</dc:language><meta property="dcterms:modified">2026-01-01T00:00:00Z</meta></metadata><manifest><item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/><item id="banner" href="banner.png" media-type="image/png"/>{plates}<item id="c0" href="c0.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c0"/></spine></package>')
        put("nav.xhtml", page("Contents", '<nav epub:type="toc"><ol><li><a href="c0.xhtml">King Midas</a></li></ol></nav>'))
        put("c0.xhtml", page("King Midas", '<p><img src="banner.png" alt="The Golden Touch"/></p>' + body))
        put("banner.png", banner.getvalue())
        for k in alt:   # the painting without its pale printed frame, which would only leave specks
            jpg = io.BytesIO(); Image.open(OUT.parent / f"crane/{k}.jpg").convert("RGB").crop(crop[k]).save(jpg, "JPEG", quality=92); put(f"{k}.jpg", jpg.getvalue(), zipfile.ZIP_STORED)


if __name__ == "__main__":
    for n in sys.argv[1:] or ["gold_ember", "ember_row", "even", "golden_touch"]: globals()[n]()
