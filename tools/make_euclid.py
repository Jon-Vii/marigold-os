#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["pillow", "pymupdf"]
# ///
"""Make the site's Euclid: all of Book I in Oliver Byrne's edition, with its shapes set in the sentences.

  uv run --script tools/make_euclid.py SOURCES WORK_DIR

The text and the drawings are Sergey Slyusarev's edition (CC BY-SA 4.0), so the EPUB is under that licence
too. Its last chapter says so. SOURCES holds both of these:

  byrne-euclid/  https://github.com/jemmybutton/byrne-euclid
  byrne-latex/   https://github.com/jemmybutton/byrne-latex

The initials are the printer's own, cut from a scan of the 1847 book and fetched into WORK_DIR once.
LuaLaTeX must be on the PATH, with luamplib, ConTeXt's MetaFun, EB Garamond and amsmath. It draws every
shape once; this script sets the words, so the reader lays the book out in its own type.
"""
import hashlib, html, io, pathlib, re, shutil, subprocess, sys, urllib.request
import pymupdf
from PIL import Image, ImageChops

sys.path.insert(0, str(pathlib.Path(__file__).parent))
from make_site_books import SCAN, epub

SCALE = 2.3        # pixels to a TeX point, so the drawings sit with the reader's type
LINE = 64          # the tallest picture the firmware keeps in a line
SIGNS = {"therefore": "∴", "because": "∵", "perp": "⊥", "parallel": "∥", "nparallel": "∦"}
KINDS = {"prop": "pr.", "def": "def.", "ax": "ax.", "post": "post."}

# Each initial of Book I: its page in the scan, and the box round it.
INITIALS = dict(A=(50, 108, 602, 328, 845), E=(73, 956, 434, 1180, 677), F=(35, 1044, 459, 1259, 701), G=(55, 1219, 423, 1453, 667),
    I=(38, 82, 305, 304, 548), O=(34, 71, 988, 300, 1230), P=(69, 1067, 573, 1289, 822), S=(64, 106, 656, 329, 903),
    T=(42, 62, 535, 286, 778), U=(80, 116, 477, 346, 720), W=(46, 116, 522, 345, 764))

PREAMBLE = r"""\documentclass{article}
\usepackage{byrne,amsmath,amssymb,xcolor,graphicx,ebgaramond}
\definecolor{byred}{rgb}{0.85,0.3,0.1}\definecolor{byblue}{rgb}{0.15,0.35,0.6}
\definecolor{byyellow}{rgb}{0.95,0.7,0.1}\definecolor{byblack}{rgb}{0,0,0}
\def\mpPre{u:=1cm;}
\newbox\page
\def\emit#1{\setbox\page\hbox{\kern4pt#1\kern4pt}\ht\page=\dimexpr\ht\page+4pt\relax\dp\page=\dimexpr\dp\page+4pt\relax
  \pagewidth=\wd\page\pageheight=\dimexpr\ht\page+\dp\page\relax\hoffset=-1in\voffset=-1in\shipout\box\page}
\begin{document}
"""


def group(s, i, a="{", b="}"):
    """The text inside the brackets that open at s[i], and where they end."""
    depth = 0
    for j in range(i, len(s)):
        if s[j - 1] == "\\" and j > i: continue  # \{ and \} are ink
        depth += (s[j] == a) - (s[j] == b)
        if depth == 0: return s[i + 1:j], j + 1
    raise SystemExit(f"unclosed {a} at: {s[i:i + 80]!r}")


def command(s, i):
    """A command at s[i] with its arguments: (name, options, arguments, end)."""
    m = re.compile(r"\\([A-Za-z]+\*?|.)", re.S).match(s, i); j = m.end(); options, arguments = [], []
    if not m[1][0].isalpha() or m[1] in SIGNS: return m[1], options, arguments, j
    while True:
        k = j + len(re.match(r"\s*", s[j:])[0])
        if s[k:k + 1] == "[": t, j = group(s, k, "[", "]"); options.append(t)
        elif s[k:k + 1] == "{": t, j = group(s, k); arguments.append(t)
        else: return m[1], options, arguments, j


def reference(names):
    out = []
    for n in names.split(","):
        n = n.strip()
        if n == r"\hypref": out.append("hyp.")
        elif n == r"\constref": out.append("const.")
        else: kind, where = n.split(":"); out.append(f"{KINDS[kind]} {roman(where.split('.')[1])}.")
    return "(" + ", ".join(out) + ")"


def roman(r):
    v = [dict(I=1, V=5, X=10, L=50)[c] for c in r]
    return sum(-a if a < b else a for a, b in zip(v, v[1:] + [0]))


class Book:
    def __init__(self):
        self.tex = []; self.pages = 0; self.wanted = []  # (page, key)

    def draw(self, tex, word, kind="line"):
        """Ask for a picture, and leave its place in the text."""
        self.tex.append(r"\emit{" + tex + "}"); self.pages += 1; self.wanted.append(kind)
        return f"\0{self.pages - 1}|{html.escape(word)}\0"

    def words(self, s, maths=False):
        """TeX to XHTML, with a mark where each picture goes."""
        out = []; i = 0
        while i < len(s):
            c = s[i]
            if c == "%": i = s.find("\n", i) + 1 or len(s)
            elif c == "$":
                j = i + 1
                while s[j] != "$": j += 1
                t = s[i + 1:j]; i = j + 1
                if r"\left" in t:  # a brace round several lines is drawn whole, but not the ∴ before it
                    k = t.index(r"\left"); k = 0 if "aligned" in t and t[:k].strip() == r"\therefore" else k
                    out += [self.words(t[:k], True), self.draw("$" + re.sub(r"\\byref\{([^}]*)\}", lambda m: reference(m[1]), t[k:]) + "$", "Several lines, braced together", "rows" if "aligned" in t else "brace")]
                else: out.append(self.words(t, True))
            elif c == "\\":
                name, options, arguments, j = command(s, i); tex = s[i:j]
                if name in SIGNS: out.append(" " + self.draw(f"${tex}$", SIGNS[name], "sign") + " "); i = j
                elif name == "byref": out.append(" " + reference(arguments[0])); i = j
                elif name == "emph": out.append(f"<i>{self.words(arguments[0])}</i>"); i = j
                elif name == "mbox": out.append(self.words(arguments[0])); i = j
                elif name == "offsetPicture": out.append(self.words(arguments[2])); i = j  # it only closes up lines
                elif name in "\\ ,": out.append(" "); i = j
                elif name in ("begin", "end", "noindent", "vfill", "pagebreak", "qed", "item"): i = j
                elif name == "defineNewPicture": self.tex.append(tex); i = j
                elif name == "drawCurrentPictureInMargin": out.append("\n\n" + self.draw(r"\drawCurrentPicture", "Figure", "figure") + "\n\n"); i = j
                elif name == "vskip": i = s.index("\n", i)
                elif name.startswith(("draw", "polygon", "triangle", "angle", "point")):
                    out.append(self.draw(tex, "right angle" if name == "drawRightAngle" else "two right angles" if name == "drawTwoRightAngles" else next((w for w in ("angle", "line", "circle", "arc", "point") if w in name.lower() and "triangle" not in name), "figure"))); i = j
                else: raise SystemExit(f"no rule for \\{name}: {s[i:i + 100]!r}")
            elif c == "^" and s[i + 1] == "2": out.append("²"); i += 2
            elif c == "~": out.append(" "); i += 1
            elif maths and c == "-": out.append("–"); i += 1
            elif maths and c in "{}": i += 1
            else: out.append(html.escape(c, quote=False)); i += 1
        return "".join(out)

    def paragraphs(self, s):
        out = []
        for p in re.split(r"\n\s*\n", self.words(s)):
            p = re.sub(r"\s+", " ", p).strip()
            p = re.sub(r" ([;:,.])", r"\1", re.sub(r"([;:,.]) ?\(", r"\1 (", p))
            if p: out.append(f"<p>{p}</p>")
        return "".join(out)


def pictures(book, pdf, scans, letters):
    """Each page of the PDF as a PNG, shapes drawn alike kept once."""
    files = {}; names = {}
    def add(im, room=0):
        if room: on = Image.new("RGB", (im.width, im.height + room), "white"); on.paste(im, (0, 0)); im = on
        b = io.BytesIO(); im.quantize(16).save(b, "PNG", optimize=True); d = b.getvalue()
        return files.setdefault(d, f"{len(files)}.png")
    def ink(im): return im.crop(ImageChops.difference(im, Image.new("RGB", im.size, "white")).point(lambda v: 255 if v > 24 else 0).getbbox())
    for n, (page, kind) in enumerate(zip(pymupdf.open(pdf), book.wanted, strict=True)):
        def at(scale):
            p = page.get_pixmap(matrix=pymupdf.Matrix(scale * 72.27 / 72, scale * 72.27 / 72), alpha=False)
            return ink(Image.frombytes("RGB", (p.width, p.height), p.samples))
        im = at(SCALE); k = 1
        if kind == "figure": k = min(1.5, 330 / im.width, 300 / im.height)
        elif kind == "rows": k = min(1, 420 / im.width)
        else: k = min(1, LINE / im.height, 420 / im.width)
        if k != 1: im = at(SCALE * k)
        # A line stands as high as a dash, and not on the foot of the words.
        if kind == "line" and im.height <= 9: names[n] = add(im, 5)
        # Rows of text keep their size, so they stand alone: too tall for a line.
        elif kind == "rows": names[n] = add(im, max(0, 2 * LINE + 2 - im.height))
        else: names[n] = add(im)
    drawn = {}
    for letter in sorted(letters):
        n, *box = INITIALS[letter]; f = scans / f"byrne-{n}.jpg"
        if not f.exists(): f.write_bytes(urllib.request.urlopen(urllib.request.Request(SCAN.format(n), headers={"User-Agent": "Mozilla/5.0"}), timeout=90).read())
        im = Image.open(f).convert("L").crop(box).point(lambda v: max(0, min(255, (v - 45) * 255 // 140)))  # the paper white, the ink black
        drawn[letter] = add(im.resize((round(im.width * LINE / im.height), LINE), Image.LANCZOS))
    return {f: d for d, f in files.items()}, names, drawn


def main(sources, work):
    work.mkdir(parents=True, exist_ok=True); book = Book()
    source = (sources / "byrne-euclid/byrne-en-latex.tex").read_text()
    first = source[source.index(r"\part{Book I}"):source.index(r"\part{Book II}")]
    definitions, postulates, axioms, propositions = re.split(r"\\chapter\*\{\w+\}", first)[1:]
    chapters = []
    for title, kind, part in (("Definitions", "definition", definitions), ("Postulates", "postulate", postulates), ("Axioms", "axiom", axioms)):
        # A definition's drawing is made just before its heading, and belongs under it.
        part = re.sub(r"(\\defineNewPicture(?:\[[^\]]*\])*\{(?:(?!\\start).)*?\n\})\s*(\\start\w+\{\}\\bylabel\{[^}]*\})", r"\2\n\1", part, flags=re.S)
        body = ""
        for n, t in enumerate(re.split(rf"\\start{kind}\{{\}}\\bylabel\{{[^}}]*\}}", part)[1:], 1):
            body += f"<h2>{n}</h2>" + book.paragraphs(re.sub(r"\\item", r"\n\n", t))
        chapters.append((title, body))
    letters = set()
    for m in re.split(r"\\start(?=problem|theorem)", propositions)[1:]:
        heading, i = group(m, m.index("{")); _, _, _, i = command(m, m.index(r"\bylabel")); numeral = re.match(r"Prop\.? (\w+)\.", heading)[1]
        j = m.index(r"\problem", i); name, options, (letter, small, statement), k = command(m, j)
        book.words(m[i:j].replace(r"\drawCurrentPictureInMargin", ""))
        figure = book.draw(r"\drawCurrentPicture", "Figure", "figure"); letters.add(letter)
        statement = re.sub(r"\s+", " ", book.words(statement)).strip()
        body = book.paragraphs(re.sub(r"\\startsubproposition\{([^}]*)\}", r"\n\n\1\n\n", m[k:]))
        statement = "".join(t if t.startswith("\0") or not t.strip() else f"<i>{t}</i>" for t in re.split("(\0[^\0]*\0)", statement))
        lead = small.upper() + " "
        chapters.append((f"Proposition {numeral}", f'<div class="figleft">\1{letter}\1</div><p>{lead}{statement}</p><p>{figure}</p>{body.removesuffix("</p>")} {"Q. E. F." if m.startswith("problem") else "Q. E. D."}</p>'))
    if len(chapters) != 3 + 48: raise SystemExit(f"{len(chapters) - 3} propositions, not 48")
    chapters.append(("About this edition", "<p>Oliver Byrne’s <i>The First Six Books of the Elements of Euclid</i> was printed by Charles Whittingham for William Pickering in London, in 1847. This is the whole of its first book.</p>"
        "<p style=\"text-align:left\">The initials are cut from that printing. The text and drawings are from Sergey Slyusarev’s edition, github.com/jemmybutton/byrne-euclid, under the Creative Commons Attribution-ShareAlike 4.0 licence. They were set again here for small e-readers. This book is under the same licence: creativecommons.org/licenses/by-sa/4.0</p>"))

    for f in ("byrne.mp", "byrne.sty"): shutil.copy(sources / "byrne-latex" / f, work)
    tex = PREAMBLE + "\n".join(book.tex) + "\n\\end{document}\n"; stamp = work / "drawn"; now = hashlib.sha256(tex.encode()).hexdigest()
    if not stamp.exists() or stamp.read_text() != now:
        (work / "shapes.tex").write_text(tex)
        run = subprocess.run(["lualatex", "-interaction=nonstopmode", "-halt-on-error", "shapes.tex"], cwd=work, capture_output=True, text=True, errors="replace")
        if run.returncode: raise SystemExit(run.stdout[-3000:])
        log = (work / "shapes.log").read_text(errors="replace")
        if re.search(r"^(!|>> |.*Undefined control)", log, re.M): print("see", work / "shapes.log", file=sys.stderr)
        stamp.write_text(now)
    files, names, drawn = pictures(book, work / "shapes.pdf", work, letters)
    def place(t):
        t = re.sub("\0(\\d+)\\|([^\0]*)\0", lambda m: f'<img src="{names[int(m[1])]}" alt="{m[2]}"/>', t)
        return re.sub("\1(.)\1", lambda m: f'<img src="{drawn[m[1]]}" alt="{m[1]}"/>', t)
    print(book.pages, "drawings")
    epub("euclid", "Euclid’s Elements, Book I", "Oliver Byrne", [(t, place(b)) for t, b in chapters], files)


if __name__ == "__main__":
    if len(sys.argv) != 3: raise SystemExit(__doc__)
    main(*map(pathlib.Path, sys.argv[1:]))
