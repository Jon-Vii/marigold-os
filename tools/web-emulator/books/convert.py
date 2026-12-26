"""Convert Project Gutenberg plain texts to the web emulator's book markup.

Markup: '# ' chapter heading, '~ ' centered verse line, blank-line
paragraphs. Normalizes typography the 1-bit Literata bitmaps may lack.
"""

import re
import sys

OUT = sys.argv[2] if len(sys.argv) > 2 else "."
SRC = sys.argv[1] if len(sys.argv) > 1 else "."

ROMAN = {
    "I": "One", "II": "Two", "III": "Three", "IV": "Four", "V": "Five",
    "VI": "Six", "VII": "Seven", "VIII": "Eight", "IX": "Nine", "X": "Ten",
    "XI": "Eleven", "XII": "Twelve",
}


SMALL_WORDS = {"a", "an", "and", "of", "the", "in", "on", "his", "her", "to", "with", "at", "by", "for"}


def title_case(text: str) -> str:
    words = text.lower().split()
    out = []
    for index, word in enumerate(words):
        if index > 0 and word in SMALL_WORDS:
            out.append(word)
        else:
            out.append(word[:1].upper() + word[1:])
    return " ".join(out)


def normalize(text: str) -> str:
    for a, b in [
        ("“", '"'), ("”", '"'), ("‘", "'"), ("’", "'"),
        ("Æ", "Ae"), ("æ", "ae"), ("Œ", "Oe"), ("œ", "oe"),
        ("…", "..."), ("–", "-"), (" ", " "),
        ("—", "--"),
        ("ê", "e"), ("é", "e"), ("è", "e"), ("ë", "e"), ("â", "a"),
        ("à", "a"), ("ô", "o"), ("î", "i"), ("ç", "c"), ("ï", "i"),
        ("ü", "u"), ("ñ", "n"), ("«", '"'), ("»", '"'),
        ("_", ""),  # PG italics markers
    ]:
        text = text.replace(a, b)
    return text


def body(path: str) -> list[str]:
    raw = open(path, encoding="utf-8").read()
    raw = raw.split("***", 2)[2]          # after START sentinel
    raw = raw.rsplit("*** END", 1)[0]
    return normalize(raw).splitlines()


def flush(par: list[str], out: list[str]) -> None:
    if par:
        out.append(" ".join(word for word in " ".join(par).split()))
        out.append("")
        par.clear()


def alice() -> None:
    lines = body(f"{SRC}/alice.txt")
    out: list[str] = []
    par: list[str] = []
    i = 0
    while i < len(lines):
        line = lines[i]
        match = re.match(r"^CHAPTER ([IVX]+)\.\s*$", line)
        if match:
            flush(par, out)
            title = lines[i + 1].strip()
            out.append(f"# {ROMAN[match.group(1)]}. {title}")
            out.append("")
            i += 2
            continue
        if not line.strip():
            flush(par, out)
        elif re.match(r"^\s{4,}\S", line):
            flush(par, out)
            out.append("~ " + line.strip())
        else:
            par.append(line.strip())
        i += 1
    flush(par, out)
    text = "\n".join(out)
    text = text.split("# One.", 1)[1]
    open(f"{OUT}/alice.txt", "w").write("# One." + text.rstrip() + "\n")


def carol() -> None:
    lines = body(f"{SRC}/carol.txt")
    out: list[str] = []
    par: list[str] = []
    for line in lines:
        match = re.match(r"^STAVE ([IVX]+):\s*(.+)$", line)
        if match:
            flush(par, out)
            out.append(f"# Stave {ROMAN[match.group(1)]}: {title_case(match.group(2))}")
            out.append("")
        elif not line.strip():
            flush(par, out)
        elif re.match(r"^\s{6,}\S", line):
            flush(par, out)
            out.append("~ " + line.strip())
        else:
            par.append(line.strip())
    flush(par, out)
    text = "\n".join(out)
    text = "# Stave" + text.split("# Stave", 1)[1]
    open(f"{OUT}/carol.txt", "w").write(text.rstrip() + "\n")


def cap_first_alpha(word: str) -> str:
    """Capitalize the first letter, and any letter after a hyphen, so
    'anglo-french' -> 'Anglo-French' and '"thunder' -> '"Thunder'."""
    out = []
    cap_next = True
    for ch in word:
        if cap_next and ch.isalpha():
            out.append(ch.upper())
            cap_next = False
        else:
            out.append(ch)
        if ch == "-":
            cap_next = True
    return "".join(out)


def head_case(text: str) -> str:
    """Title-case a heading, capitalizing through leading quotes/punctuation."""
    small = SMALL_WORDS | {"or", "nor", "but", "as"}
    words = text.lower().split()
    out = []
    for index, word in enumerate(words):
        if 0 < index < len(words) - 1 and word in small:
            out.append(word)
        else:
            out.append(cap_first_alpha(word))
    return " ".join(out)


def emit_heading(out: list[str], title: str) -> None:
    title = title.rstrip(". ")
    if out and out[-1] != "":
        out.append("")
    out.append(f"# {title}")
    out.append("")


def marker_book(name: str, marker: "re.Pattern") -> None:
    """A book whose chapters are a numeral line followed by a title line."""
    lines = body(f"{SRC}/{name}.txt")
    out: list[str] = []
    par: list[str] = []
    started = False
    i = 0
    while i < len(lines):
        line = lines[i]
        if marker.match(line):
            j = i + 1
            while j < len(lines) and not lines[j].strip():
                j += 1
            title = head_case(lines[j].strip()) if j < len(lines) else ""
            flush(par, out)
            emit_heading(out, title)
            started = True
            i = j + 1
            continue
        if not started:
            i += 1
            continue
        if not line.strip():
            flush(par, out)
        else:
            par.append(line.strip())
        i += 1
    flush(par, out)
    text = "\n".join(out)
    text = "# " + text.split("# ", 1)[1]      # drop front matter/TOC
    open(f"{OUT}/{name}.txt", "w").write(text.rstrip() + "\n")


ROMAN_LINE = re.compile(r"^\s*[IVXLC]+\.\s*$")            # ' I.'  'II.'

alice()
carol()
marker_book("timemachine", ROMAN_LINE)
for name in ["alice", "carol", "timemachine"]:
    text = open(f"{OUT}/{name}.txt").read()
    chapters = text.count("\n# ") + text.startswith("# ")
    print(name, len(text), "bytes,", chapters, "chapters")
