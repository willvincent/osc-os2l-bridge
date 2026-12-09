#!/usr/bin/env python3
"""Builds the user manual: docs/manual/chapters/*.html → one page → PDF.

    python3 docs/manual/build.py            # → docs/manual/build/manual.pdf
    python3 docs/manual/build.py --html     # the joined HTML only (open it in a browser)
    python3 docs/manual/build.py --chapters=2   # only the first two chapters

The app's name and version come from src-tauri/tauri.conf.json (productName, version),
so a rename or release needs nothing here. In the chapters write {{APP}} for the name,
{{SUBTITLE}} for what it is (the cover) and {{VERSION}} for the version. Shortcuts: <kbd>Ctrl+R</kbd> is written
the Windows way and shows the Mac's too (⌘R), see keys().

Printing uses headless Chromium / Chrome (page margin boxes need 131+).
"""
import json
import pathlib
import re
import shutil
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent
BUILD = HERE / "build"
BROWSERS = [
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    "chromium", "chromium-browser", "google-chrome", "chrome",
    r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
]


SUBTITLE = "djay to OS2L / MIDI bridge for SoundSwitch"


def tauri_conf() -> dict:
    return json.loads((ROOT / "src-tauri" / "tauri.conf.json").read_text(encoding="utf-8"))


# --chapters=N builds only the first N written chapters (a sample to look at).
LIMIT = next((int(a.split("=")[1]) for a in sys.argv if a.startswith("--chapters=")), 0)

MAC = {"Ctrl": "⌘", "Shift": "⇧", "Alt": "⌥"}


def keys(m: re.Match) -> str:
    """<kbd>Ctrl+Shift+N</kbd> → keycaps for Ctrl+Shift+N and, beside them, the Mac's ⇧⌘N.
    Only combos with Ctrl or Alt differ by system; anything else is one keycap."""
    combo = m.group(1)
    parts = combo.split("+")
    mods = parts[:-1]
    if combo in (",", ".", "`", "[", "]", "/", "-", "="):   # a lone punctuation key: drawn bigger, or it's a speck
        if combo in "`'":   # these sit at the top of the line: the glyph moved down into the key
            return '<kbd class="punct high"><span>%s</span></kbd>' % combo
        if combo in "[]":   # tall glyphs: ordinary size, or the key balloons
            return '<kbd class="punct tall">%s</kbd>' % combo
        return '<kbd class="punct">%s</kbd>' % combo
    if combo in ("Ctrl", "Alt"):   # a lone modifier: "Hold Ctrl", "Alt+click" written apart
        mac = "⌘" if combo == "Ctrl" else "⌥ Option"
        return ('<span class="combo"><kbd>%s</kbd><span class="or">or</span><kbd class="mac">%s</kbd></span>'
                % (combo, mac))
    if not mods or not all(p in MAC for p in mods) or not ({"Ctrl", "Alt"} & set(mods)):
        return "<kbd>%s</kbd>" % combo
    # Apple's order: Option, Shift, Command.
    mac = "".join(MAC[p] for p in ["Alt", "Shift", "Ctrl"] if p in mods) + parts[-1]
    return ('<span class="combo"><kbd>%s</kbd><span class="or">or</span><kbd class="mac">%s</kbd></span>'
            % (combo, mac))


OPENER = """<section class="opener">
  %(hero)s
  <div class="bignum">%(n)02d</div>
  <div class="shade"></div>
  <div class="opener-text">
    <p class="eyebrow">Chapter %(n)d</p>
    <h1 id="%(id)s">%(title)s</h1>
    %(lead)s
  </div>
  <div class="contents"><h4>In this chapter</h4><ol>%(sections)s</ol></div>
</section>
"""

# A chapter's footer: where you are in accent colour, the page number in the corner.
PAGE_RULES = """@page ch%(n)d {
  @bottom-right { content: "Chapter %(n)d   \\00B7   %(plain)s"; font: 450 7.5pt -apple-system, "Segoe UI", "Helvetica Neue", Arial, sans-serif;
    color: #1f5fd1; vertical-align: top; padding-top: 0.44in; }
  @bottom-right-corner { content: counter(page); font: 450 7.5pt -apple-system, "Segoe UI", "Helvetica Neue", Arial, sans-serif; color: #5c5c66;
    vertical-align: top; text-align: left; padding: 0.44in 0 0 0.22in; }
}
"""


def image_size(path: pathlib.Path) -> tuple:
    out = subprocess.run(["magick", "identify", "-format", "%w %h", str(path)], capture_output=True, text=True).stdout
    w, h = out.split()
    return int(w), int(h)


def pinned(m: re.Match) -> str:
    """An annotated picture (<div class="pic"><img src=…><div class="pins"><span class="pin"
    style="left:x%;top:y%">n</span>…</div></div>) as one inline SVG: Chromium leaves stray
    pins behind on the page before when an absolutely positioned overlay moves to the next."""
    src = m.group(1)
    w, h = image_size(HERE / "chapters" / src)
    r = w * 0.03
    marks = []
    for x, y, n in re.findall(r'left:([\d.]+)%;top:([\d.]+)%">(\d+)<', m.group(2)):
        cx, cy = float(x) * w / 100, float(y) * h / 100
        marks.append('<circle cx="%.1f" cy="%.1f" r="%.1f" fill="#1f5fd1" stroke="#ffffff" stroke-opacity="1" stroke-width="%.1f"/>'
                     '<text x="%.1f" y="%.1f" font-size="%.1f" text-anchor="middle" dominant-baseline="central" '
                     'font-family="-apple-system, Helvetica, Arial, sans-serif" font-weight="650" fill="#ffffff">%s</text>' % (cx, cy, r, r * 0.22, cx, cy + r * 0.04, r * 1.15, n))
    return ('<div class="pic"><svg viewBox="0 0 %d %d" xmlns="http://www.w3.org/2000/svg"><image href="%s" width="%d" height="%d"/>%s</svg></div>'
            % (w, h, src, w, h, "".join(marks)))


def outline() -> list:
    rows = []
    for line in (HERE / "outline.txt").read_text(encoding="utf-8").splitlines():
        if line.strip() and not line.startswith("#"):
            parts = [x.strip() for x in line.split("|")]
            rows.append({"id": parts[0], "title": parts[1], "desc": parts[2] if len(parts) > 2 else ""})
    return rows


KEEP_CHARS = 1100   # a section this short (in text) moves to the next page whole


def keep_short(body: str) -> str:
    """Wraps each short <h2> section (no figure, picture pair or table) in a block that
    doesn't split, so a page break never leaves its last note or line alone on a page:
    the heading moves to the next page with it."""
    parts = re.split(r"(?=<h2[\s>])", body)
    out = []
    for part in parts:
        text = re.sub(r"<[^>]+>", "", part)
        if (part.startswith("<h2") and len(text) <= KEEP_CHARS
                and not re.search(r"<(figure|table|img)|class=\"pair", part)):
            part = '<div class="keep">%s</div>\n' % part
        out.append(part)
    return "".join(out)


def hero_html(name: str) -> str:
    """A hero picture if the chapter names one that exists in images/; else the dark gradient from manual.css."""
    if name and (HERE / "images" / name).exists():
        return '<img class="hero" src="../images/%s" alt="">' % name
    return '<div class="hero"></div>'


def chapter(text: str, n: int) -> tuple:
    """A chapter file: a <header data-hero="..."> with its <h1 id> and an optional
    <p class="lead">, then the body. The opener lists the body's <h2>s.
    Returns (id, html, css)."""
    head = re.search(r'<header data-hero="([^"]*)">(.*?)</header>', text, re.S)
    if not head:
        sys.exit("A chapter needs <header data-hero=...> (the value may be empty: dark gradient)")
    h = head.group(2)
    h1 = re.search(r'<h1 id="([^"]+)">(.*?)</h1>', h, re.S)
    lead = re.search(r'<p class="lead">.*?</p>', h, re.S)
    body = text[:head.start()] + text[head.end():]
    body = re.sub(r'<div class="pic"><img src="([^"]+)"[^>]*><div class="pins">(.*?)</div></div>', pinned, body, flags=re.S)
    body = keep_short(body)
    sections = "".join("<li>%s</li>" % re.sub(r"<[^>]+>", "", t) for t in re.findall(r"<h2[^>]*>(.*?)</h2>", body, re.S))
    plain = re.sub(r"<[^>]+>", "", h1.group(2))
    vals = {"n": n, "id": h1.group(1), "title": h1.group(2), "plain": plain.replace('"', ""),
            "hero": hero_html(head.group(1)), "lead": lead.group(0) if lead else "", "sections": sections}
    html = OPENER % vals + '<section class="chapter" style="page: ch%d">\n%s\n</section>\n' % (n, body)
    return h1.group(1), html, PAGE_RULES % vals


def join(pages: dict | None = None) -> pathlib.Path:
    conf = tauri_conf()
    app, version, subtitle = conf["productName"], conf["version"], SUBTITLE
    template = (HERE / "manual.html").read_text(encoding="utf-8")
    rows = outline()
    files = {}
    for c in sorted((HERE / "chapters").glob("*.html")):
        m = re.search(r'<h1 id="([^"]+)"', c.read_text(encoding="utf-8"))
        if m:
            files[m.group(1)] = c
    body, css, toc = [], [], []
    n = 0
    for row in rows:
        if row["id"] in files and (LIMIT == 0 or n < LIMIT):
            n += 1
            cid, html, rule = chapter(files[row["id"]].read_text(encoding="utf-8"), n)
            body.append(html)
            css.append(rule)
            toc.append('<li><span class="n">%d</span><a href="#%s">%s</a><span class="dots"></span><span class="pg">%s</span></li>'
                       % (n, cid, row["title"], (pages or {}).get(n, "")))
        else:
            toc.append('<li class="planned"><span class="n"></span><span class="t">%s</span><span class="dots"></span><span class="pg">in progress</span></li>'
                       % row["title"])
    style = (HERE / "manual.css").read_text(encoding="utf-8") + "\n" + "".join(css)
    page = template.replace("{{STYLE}}", style).replace("{{CHAPTERS}}", "\n".join(body)).replace("{{TOC}}", "\n".join(toc))
    page = page.replace("{{APP}}", app).replace("{{SUBTITLE}}", subtitle).replace("{{VERSION}}", version)
    page = re.sub(r"<kbd>([^<]+)</kbd>", keys, page)
    BUILD.mkdir(exist_ok=True)
    out = BUILD / "manual.html"
    out.write_text(page, encoding="utf-8")
    return out


def browser() -> str:
    for b in BROWSERS:
        if pathlib.Path(b).exists() or shutil.which(b):
            return b
    sys.exit("No Chromium / Chrome found to print the PDF (see BROWSERS in build.py)")


def print_pdf(html: pathlib.Path, pdf: pathlib.Path) -> None:
    subprocess.run([browser(), "--headless", "--disable-gpu", "--no-pdf-header-footer",
                    "--allow-file-access-from-files", "--virtual-time-budget=10000",
                    "--print-to-pdf=%s" % pdf, html.as_uri()],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def chapter_pages(pdf: pathlib.Path) -> dict:
    """{chapter number: page} read back from the PDF with Ghostscript (Chromium can't
    number pages in the contents itself). {} without Ghostscript."""
    gs = shutil.which("gs") or ("/opt/homebrew/bin/gs" if pathlib.Path("/opt/homebrew/bin/gs").exists() else None)
    if not gs:
        return {}
    import tempfile
    pages = {}
    with tempfile.TemporaryDirectory() as tmp:
        subprocess.run([gs, "-q", "-dNOPAUSE", "-dBATCH", "-sDEVICE=txtwrite",
                        "-sOutputFile=%s/p%%04d.txt" % tmp, str(pdf)], capture_output=True)
        for f in sorted(pathlib.Path(tmp).glob("p*.txt")):
            m = re.search(r"CHAPTER\s+(\d+)", f.read_text(errors="ignore"))
            if m and int(m.group(1)) not in pages:
                pages[int(m.group(1))] = int(f.stem[1:])
    return pages


def main() -> None:
    html = join()
    if "--html" in sys.argv:
        print(html)
        return
    pdf = BUILD / "manual.pdf"
    print_pdf(html, pdf)
    pages = chapter_pages(pdf)
    if pages:   # again, with the contents' page numbers
        print_pdf(join(pages), pdf)
        missing = [n for n in range(1, len(pages) + 1) if n not in pages]
        if missing:
            print("WARNING: no page found for chapter(s) %s: their contents lines have no page number" % missing, file=sys.stderr)
    else:
        print("WARNING: the contents has NO page numbers: Ghostscript (gs) wasn't found or found no chapter pages. "
              "Install it (brew install ghostscript) and build again.", file=sys.stderr)
    print(pdf)


if __name__ == "__main__":
    main()
