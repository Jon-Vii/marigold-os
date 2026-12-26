#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["pillow"]
# ///
"""Make the illustrated books on the site's reader from Project Gutenberg's public-domain texts.

  uv run --script tools/make_site_books.py CACHE_DIR [alice] [byrne]

alice   Lewis Carroll's text (#11) with John Tenniel's 42 engravings (#114), each at its scene.
byrne   A leaf of Oliver Byrne's Euclid of 1847, as printed. make_euclid.py makes the book.

Sources are fetched into CACHE_DIR once. The Golden Touch comes from paint_site_art.py.
"""
import html, io, pathlib, re, sys, urllib.request, zipfile
from PIL import Image

OUT = pathlib.Path(__file__).resolve().parent.parent / "site/shared/art"
WEB = "https://www.gutenberg.org"


def get(cache, path):
    f = cache / re.sub(r"\W+", "_", path)
    if not f.exists():
        with urllib.request.urlopen(urllib.request.Request(f"{WEB}/{path}", headers={"User-Agent": "Mozilla/5.0"}), timeout=60) as r:
            f.write_bytes(r.read())
    return f.read_bytes()


def picture(data, wide=440, high=560):
    """Fit the page's width, in greys, so the firmware does the last step to ink."""
    im = Image.open(io.BytesIO(data)).convert("RGBA"); on = Image.new("RGBA", im.size, "white"); on.alpha_composite(im); im = on.convert("L")
    k = min(wide / im.width, high / im.height, 1); im = im.resize((round(im.width * k), round(im.height * k)), Image.LANCZOS)
    b = io.BytesIO(); im.quantize(16).save(b, "PNG", optimize=True); return b.getvalue()


def epub(name, title, author, chapters, pictures):
    """chapters: (title, body html). pictures: {file name: bytes}."""
    head = '<?xml version="1.0" encoding="utf-8"?>\n'
    page = lambda t, b: head + f'<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops" xml:lang="en"><head><title>{t}</title></head><body>{b}</body></html>'
    with zipfile.ZipFile(OUT / f"{name}.epub", "w") as z:
        def put(path, data, how=zipfile.ZIP_DEFLATED):
            i = zipfile.ZipInfo(path, (2026, 1, 1, 0, 0, 0)); i.compress_type = how; z.writestr(i, data)
        put("mimetype", "application/epub+zip", zipfile.ZIP_STORED)
        put("META-INF/container.xml", head + '<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>')
        items = "".join(f'<item id="c{i}" href="c{i}.xhtml" media-type="application/xhtml+xml"/>' for i in range(len(chapters))) + "".join(f'<item id="p{i}" href="{p}" media-type="image/png"/>' for i, p in enumerate(pictures))
        put("book.opf", head + f'<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="id">marigold-{name}</dc:identifier><dc:title>{title}</dc:title><dc:creator>{author}</dc:creator><dc:language>en</dc:language><meta property="dcterms:modified">2026-01-01T00:00:00Z</meta></metadata><manifest><item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>{items}</manifest><spine>' + "".join(f'<itemref idref="c{i}"/>' for i in range(len(chapters))) + "</spine></package>")
        put("nav.xhtml", page("Contents", '<nav epub:type="toc"><ol>' + "".join(f'<li><a href="c{i}.xhtml">{t}</a></li>' for i, (t, _) in enumerate(chapters)) + "</ol></nav>"))
        for i, (t, b) in enumerate(chapters): put(f"c{i}.xhtml", page(t, f"<h1>{t}</h1>{b}"))
        for p, d in pictures.items(): put(p, d, zipfile.ZIP_STORED)
    print(name, len(chapters), "chapters,", len(pictures), "pictures,", (OUT / f"{name}.epub").stat().st_size // 1024, "KB")


# Picture n goes after the first paragraph, from the last picture on, that holds these words.
SCENES = [(2, "took a watch out of its waistcoat-pocket"), (3, "came upon a low curtain"), (4, "DRINK ME"), (5, "Curiouser and curiouser"), (6, "trotting along in a great hurry"),
    (7, "up to her chin in salt water"), (8, "O Mouse, do you know the way out"), (10, "they all sat down at once, in a large ring"), (9, "We beg your acceptance of this elegant thimble"),
    (11, "one arm out of the window"), (12, "made a snatch in the air"), (13, "there goes Bill"), (14, "An enormous puppy"), (15, "looked at each other for some time in silence"),
    (16, "You are old, Father William"), (17, "turned a back-somersault"), (18, "Pray, how did you manage to do it"), (19, "balanced an eel"), (20, "For the Duchess. An invitation"),
    (21, "sitting on a three-legged stool"), (22, "it was neither more nor less than a pig"), (23, "sitting on a bough of a tree"), (24, "beginning with the end of the tail"),
    (25, "table set out under a tree"), (26, "Twinkle, twinkle, little bat"), (27, "trying to put the Dormouse into the teapot"), (28, "Look out now, Five"), (29, "Off with her head"),
    (30, "managing her flamingo"), (31, "The executioner’s argument was"), (32, "tucked her arm affectionately"), (33, "came upon a Gryphon"), (34, "Once,” said the Mock Turtle at last"),
    (35, "began solemnly dancing round and round Alice"), (36, "Tis the voice of the Lobster"), (1, "King and Queen of Hearts were seated"), (37, "blew three blasts on the trumpet"),
    (38, "teacup in one hand"), (39, "hurriedly left the court"), (40, "tipped over the jury-box"), (41, "spreading out the verses on his knee"), (42, "flying down upon her")]


def alice(cache):
    z = zipfile.ZipFile(io.BytesIO(get(cache, "ebooks/11.epub3.images"))); names = sorted((n for n in z.namelist() if re.search(r"-h-\d+\.htm", n)), key=lambda n: int(re.search(r"-h-(\d+)", n)[1]))
    todo = list(SCENES); chapters = []; pictures = {}
    for n in names:
        t = z.read(n).decode(); h = re.search(r"<h2[^>]*>(.*?)</h2>", t, re.S)
        if not h or "CHAPTER" not in h[1]: continue
        title = " ".join(re.sub("<[^>]+>", " ", h[1]).split()).split(".", 1)[1].strip()
        body = re.sub(r'<(/?)(?!/?(?:p|i|em|b|br)\b)[^>]+>', "", re.sub(r"<!--.*?-->|<span[^>]*pagenum.*?</span>", "", t[h.end():t.rfind("</body>")], flags=re.S))
        out = ""
        for m in re.finditer(r"<p\b[^>]*>(.*?)</p>", body, re.S):
            p = " ".join(m[1].split())
            if not re.sub(r"[\s*]|&\w+;|<[^>]+>", "", p): continue
            out += f"<p>{p}</p>"
            plain = " ".join(html.unescape(re.sub("<[^>]+>", "", p)).split())
            while todo and todo[0][1].lower() in plain.lower():
                k = todo.pop(0)[0]; pictures[f"{k:02}.png"] = picture(get(cache, f"files/114/114-h/images/alice{k:02}a.gif")); out += f'<p><img src="{k:02}.png" alt="Engraving by John Tenniel"/></p>'
        chapters.append((title, out))
    if todo: raise SystemExit(f"No place found for {todo[0]}, {len(todo)} left")
    epub("alice-illustrated", "Alice in Wonderland, Illustrated", "Lewis Carroll", chapters, pictures)


# Byrne's Euclid of 1847, which sets coloured shapes in its sentences where others have letters.
SCAN = "https://archive.org/download/firstsixbooksofe00byrn/page/n{}_w2400.jpg"
def byrne(cache):
    """The leaf of Proposition I itself, to set beside the reader's. make_euclid.py makes the book."""
    f = cache / "byrne-34.jpg"
    if not f.exists(): f.write_bytes(urllib.request.urlopen(urllib.request.Request(SCAN.format(34), headers={"User-Agent": "Mozilla/5.0"}), timeout=90).read())
    page = Image.open(f).convert("RGB").crop((0, 120, 1850, 2490)); page.thumbnail((940, 1200), Image.LANCZOS)
    page.save(OUT / "byrne.jpg", quality=84, optimize=True, progressive=True)


if __name__ == "__main__":
    cache = pathlib.Path(sys.argv[1]); cache.mkdir(parents=True, exist_ok=True)
    for n in sys.argv[2:] or ["alice", "byrne"]: {"alice": alice, "byrne": byrne}[n](cache)
