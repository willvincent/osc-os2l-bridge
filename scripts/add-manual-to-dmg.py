#!/usr/bin/env python3
"""Add the user manual to a Tauri-built dmg and place its icon in the window.

Usage: scripts/add-manual-to-dmg.py <built.dmg> <User Manual.pdf> <out.dmg>

Needs macOS (hdiutil) and the `ds_store` package:
    python3 -m venv .venv && .venv/bin/pip install ds_store mac_alias
    .venv/bin/python scripts/add-manual-to-dmg.py ...

Layout: the app and Applications keep Tauri's positions; the manual sits
centred beneath them on the same icon grid, and the window gets taller to fit.
The .app is never touched.
"""
import os, re, shutil, subprocess, sys, tempfile
from ds_store import DSStore, DSStoreEntry

MANUAL = "User Manual.pdf"
HEIGHT = 570                 # Tauri's window is 660x400; the extra row needs ~170pt
ROW_STEP = 180               # icon-centre spacing for the second row
PAIR_Y, MID_X = 215, 350     # centre of the app/Applications row, midpoint of the pair


def sh(*a):
    return subprocess.run(a, check=True, capture_output=True, text=True).stdout


def main(src, pdf, out):
    with tempfile.TemporaryDirectory() as t:
        rw, mnt = os.path.join(t, "rw.dmg"), os.path.join(t, "mnt")
        os.mkdir(mnt)
        sh("hdiutil", "convert", src, "-format", "UDRW", "-o", rw)
        rw += ".dmg" if not os.path.exists(rw) else ""
        cur = int(sh("hdiutil", "resize", "-limits", rw).split()[1])  # sectors
        sh("hdiutil", "resize", "-sectors", str(cur + 40960), rw)     # +20 MB
        sh("hdiutil", "attach", rw, "-nobrowse", "-noverify", "-mountpoint", mnt)
        try:
            shutil.copyfile(pdf, os.path.join(mnt, MANUAL))
            ds = os.path.join(mnt, ".DS_Store")
            with DSStore.open(ds, "r") as d:   # in-place edits corrupt the tree; rewrite whole
                entries = [(e.filename, e.code, e.type, e.value) for e in d]
            os.remove(ds)
            with DSStore.open(ds, "w+") as d:
                for f, c, ty, v in entries:
                    if (f, c) == (".", b"bwsp"):
                        x, y, w, _ = map(int, re.findall(r"\d+", v["WindowBounds"]))
                        v = dict(v, WindowBounds="{{%d, %d}, {%d, %d}}" % (x, y, w, HEIGHT))
                    d.insert(DSStoreEntry(f, c, ty, v))
                d[MANUAL]["Iloc"] = (MID_X, PAIR_Y + ROW_STEP)
        finally:
            sh("hdiutil", "detach", mnt)
        if os.path.exists(out):
            os.remove(out)
        sh("hdiutil", "convert", rw, "-format", "UDZO", "-imagekey", "zlib-level=9", "-o", out)


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    main(*sys.argv[1:])
